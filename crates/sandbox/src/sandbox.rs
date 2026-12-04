//! Agent sandboxes, enabled by `FERRIS_SANDBOX_POD_TEMPLATE`.
//!
//! An agent harness asks for a sandbox (`POST /api/sandboxes`): a pod from
//! the template on a CI node, which takes the warm image of the CI job it
//! names (`ferris-runner job-warm`, as a job pod does) and so starts with a
//! restored Bazel server. The harness polls `GET /api/sandboxes/{id}` until
//! the pod is `ready` (its readiness probe passes), talks to the endpoint it
//! answers and deletes it when the turn ends (`DELETE`).
//!
//! A request with a `command` asks for a run instead: the template's
//! entrypoint warms as for an agent and then execs the command (the pod's
//! `args`), the pod ends with it, and the sandbox reports `succeeded` or
//! `failed` with the exit code; `GET /api/sandboxes/{id}/log` answers its
//! output while the pod exists. CI jobs are runs. A run's pod drops what only
//! the agent needs ([`AGENT_ONLY`]): it runs code nobody reviewed and must not
//! carry the agent's password or model keys. A run that fetches its ref from
//! its own `git_url` also drops the GitLab credentials ([`GIT_CREDENTIALS`]),
//! which only a fetch from `CI_PROJECT_URL` uses.
//!
//! A sandbox never outlives its TTL: the pod carries it as
//! `activeDeadlineSeconds`, so the kubelet stops it even if the harness and
//! this server are gone, and the leader deletes the pods that stopped
//! ([`reap`]), a run's only `FERRIS_SANDBOX_RUN_RETENTION_SECS` after it ended
//! so its caller still reads the exit code and the log. At most
//! `FERRIS_SANDBOX_MAX` run at once.
//!
//! The template is a `v1` Pod as JSON, read again on every request; the
//! server adds a generated name, the labels, the annotations, the deadline
//! and, in its first container, `JOB_NAME` and `REPO_URL` (also as
//! `CI_JOB_NAME` and `CI_PROJECT_URL` for one more release), `FERRIS_SANDBOX_REF` and `FERRIS_SANDBOX_RUN`, plus `FERRIS_SANDBOX_GIT_URL`
//! when the request names where to fetch the ref from (`git_url`): `repo`
//! still names the repository as CI does, the identity of its warm profiles.

use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{info, warn};

use rbe_core::role::Role;
use rbe_kube::Kube;

const COMPONENT_LABEL: &str = "app.kubernetes.io/component";
const COMPONENT: &str = "agent-sandbox";
const RUN_LABEL: &str = "ferrisrbe.dev/run";
const JOB_ANNOTATION: &str = "ferrisrbe.dev/job";
const REF_ANNOTATION: &str = "ferrisrbe.dev/ref";
const OWNER_ANNOTATION: &str = "ferrisrbe.dev/owner";
const EXPIRES_ANNOTATION: &str = "ferrisrbe.dev/expires-at";
const MODE_ANNOTATION: &str = "ferrisrbe.dev/mode";
/// When `DELETE` was called on the sandbox.
const CANCELLED_ANNOTATION: &str = "ferrisrbe.dev/cancelled";
const RUN_MODE: &str = "run";
/// The most of a run's output `GET /api/sandboxes/{id}/log` answers.
const LOG_LIMIT_BYTES: u64 = 10 << 20;
const MIN_TTL: Duration = Duration::from_secs(60);

/// Sandbox settings, from the environment.
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub namespace: String,
    pub template: PathBuf,
    /// Sandboxes running at once; a request past it is `429`.
    pub max: usize,
    pub default_ttl: Duration,
    pub max_ttl: Duration,
    /// The port the sandbox serves on, answered as its endpoint.
    pub port: u16,
    /// How long a finished run stays for its caller to read.
    pub run_retention: Duration,
    /// Without HTTP auth every caller may manage sandboxes, as every other
    /// `/api/` endpoint is open then.
    pub open: bool,
    /// Where runs go instead of the template's nodes; `None` keeps them
    /// with the agents.
    pub run_placement: Option<RunPlacement>,
}

/// Where a run (a request with `command`) goes: CI's own nodes, which the
/// prefetch keeps holding the warm generations, with the label and memory
/// request of a CI job pod, so the CI scaler counts it as one. The template
/// targets the agents' node group, which no prefetch warms: a run there
/// pulled the whole generation (16 GB, 95 s) on every new node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunPlacement {
    /// `FERRIS_SANDBOX_RUN_NODE_SELECTOR`: `key=value,...`, replacing the
    /// template's.
    pub node_selector: Vec<(String, String)>,
    /// `FERRIS_SANDBOX_RUN_TOLERATIONS`: taint keys tolerated with
    /// `NoSchedule`, replacing the template's. The nodes' generation taint
    /// is left out on purpose: a run waits for a warm node.
    pub tolerations: Vec<String>,
    /// `FERRIS_SANDBOX_RUN_LABELS`: `key=value,...` set over the template's.
    pub labels: Vec<(String, String)>,
    /// `FERRIS_SANDBOX_RUN_MEMORY`: the first container's memory request.
    pub memory: Option<String>,
}

impl RunPlacement {
    /// `None` unless `FERRIS_SANDBOX_RUN_NODE_SELECTOR` is set.
    fn from_env(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let pairs = |raw: Option<String>| -> Vec<(String, String)> {
            raw.unwrap_or_default()
                .split(',')
                .filter_map(|pair| pair.trim().split_once('='))
                .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
                .collect()
        };
        let node_selector = pairs(var("FERRIS_SANDBOX_RUN_NODE_SELECTOR"));
        if node_selector.is_empty() {
            return None;
        }
        Some(Self {
            node_selector,
            tolerations: var("FERRIS_SANDBOX_RUN_TOLERATIONS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(String::from)
                .collect(),
            labels: pairs(var("FERRIS_SANDBOX_RUN_LABELS")),
            memory: var("FERRIS_SANDBOX_RUN_MEMORY"),
        })
    }

    /// Moves a run's pod to these nodes.
    fn apply(&self, pod: &mut Value) {
        let selector: serde_json::Map<String, Value> = self
            .node_selector
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect();
        pod["spec"]["nodeSelector"] = Value::Object(selector);
        pod["spec"]["tolerations"] = json!(self
            .tolerations
            .iter()
            .map(|key| json!({"key": key, "operator": "Exists", "effect": "NoSchedule"}))
            .collect::<Vec<_>>());
        if let Some(fields) = pod["spec"].as_object_mut() {
            fields.remove("affinity");
        }
        for (key, value) in &self.labels {
            pod["metadata"]["labels"][key] = json!(value);
        }
        if let Some(memory) = &self.memory {
            pod["spec"]["containers"][0]["resources"]["requests"]["memory"] = json!(memory);
        }
    }
}

impl SandboxConfig {
    /// `None` unless `FERRIS_SANDBOX_POD_TEMPLATE` names the pod template.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let var = rbe_core::env::non_empty;
        let Some(path) = var("FERRIS_SANDBOX_POD_TEMPLATE") else {
            return Ok(None);
        };
        let template = PathBuf::from(&path);
        rbe_kube::read_pod_template(&template)?;
        let namespace = rbe_kube::namespace()?;
        let number = rbe_core::env::checked_or::<u64>;
        let max_ttl = Duration::from_secs(number("FERRIS_SANDBOX_MAX_TTL_SECS", 4 * 3600)?);
        let default_ttl =
            Duration::from_secs(number("FERRIS_SANDBOX_DEFAULT_TTL_SECS", 3600)?).min(max_ttl);
        Ok(Some(Self {
            namespace,
            template,
            max: number("FERRIS_SANDBOX_MAX", 8)? as usize,
            default_ttl,
            max_ttl,
            port: number("FERRIS_SANDBOX_PORT", 4096)? as u16,
            run_retention: Duration::from_secs(number("FERRIS_SANDBOX_RUN_RETENTION_SECS", 600)?),
            open: !matches!(var("FERRIS_AUTH_ENABLED").as_deref(), Some("true" | "1")),
            run_placement: RunPlacement::from_env(var),
        }))
    }

    /// The TTL a request gets: its own within [`MIN_TTL`] and `max_ttl`, or
    /// the default.
    pub fn ttl(&self, requested: Option<u64>) -> Duration {
        requested
            .map(Duration::from_secs)
            .unwrap_or(self.default_ttl)
            .clamp(MIN_TTL, self.max_ttl)
    }

    /// The pod that serves `request` for `owner` from `template`.
    pub fn pod_for(
        &self,
        template: &Value,
        request: &SandboxRequest,
        owner: &str,
        now: DateTime<Utc>,
    ) -> Value {
        let ttl = self.ttl(request.ttl_secs);
        let expires = now + chrono::Duration::from_std(ttl).unwrap_or_default();
        let mut pod = template.clone();
        pod["metadata"]["generateName"] = json!("ferris-sandbox-");
        pod["metadata"]["namespace"] = json!(self.namespace);
        if !pod["metadata"]["labels"].is_object() {
            pod["metadata"]["labels"] = json!({});
        }
        pod["metadata"]["labels"][COMPONENT_LABEL] = json!(COMPONENT);
        pod["metadata"]["labels"][RUN_LABEL] = json!(request.run_id);
        if !pod["metadata"]["annotations"].is_object() {
            pod["metadata"]["annotations"] = json!({});
        }
        let annotations = &mut pod["metadata"]["annotations"];
        annotations[JOB_ANNOTATION] = json!(request.job);
        annotations[REF_ANNOTATION] = json!(request.git_ref);
        annotations[OWNER_ANNOTATION] = json!(owner);
        annotations[EXPIRES_ANNOTATION] = json!(expires.to_rfc3339());
        if request.command.is_some() {
            annotations[MODE_ANNOTATION] = json!(RUN_MODE);
        }
        pod["spec"]["restartPolicy"] = json!("Never");
        pod["spec"]["activeDeadlineSeconds"] = json!(ttl.as_secs());
        if request.command.is_some() {
            drop_agent_only(&mut pod["spec"], &AgentOnly::of(template));
            if request.git_url.is_some() {
                drop_env(&mut pod["spec"], |name| GIT_CREDENTIALS.contains(&name));
            }
            if let Some(placement) = &self.run_placement {
                placement.apply(&mut pod);
            }
        }
        let container = &mut pod["spec"]["containers"][0];
        if let Some(command) = &request.command {
            container["args"] = json!(command);
            if let Some(fields) = container.as_object_mut() {
                fields.remove("readinessProbe");
            }
        }
        if !container["env"].is_array() {
            container["env"] = json!([]);
        }
        let mut set = vec![
            ("JOB_NAME", request.job.as_str()),
            ("REPO_URL", request.repo.as_str()),
            ("CI_JOB_NAME", request.job.as_str()),
            ("CI_PROJECT_URL", request.repo.as_str()),
            ("FERRIS_SANDBOX_REF", request.git_ref.as_str()),
            ("FERRIS_SANDBOX_RUN", request.run_id.as_str()),
        ];
        if let Some(url) = &request.git_url {
            set.push(("FERRIS_SANDBOX_GIT_URL", url.as_str()));
        }
        if let Some(env) = container["env"].as_array_mut() {
            env.retain(|e| !set.iter().any(|(name, _)| e["name"] == *name));
            env.extend(
                set.iter()
                    .map(|(name, value)| json!({"name": name, "value": value})),
            );
        }
        pod
    }
}

/// The template annotation that lists what the template carries for the
/// agent alone, which a run drops: `{"volumes": [...], "env": [...]}`, the
/// volumes with their init containers and mounts, and the environment
/// variables, where a name ending in `*` is a prefix.
const AGENT_ONLY_ANNOTATION: &str = "ferrisrbe.dev/agent-only";

/// What a run drops from the template, as [`AGENT_ONLY_ANNOTATION`] lists it.
#[derive(Debug, Default, PartialEq, Deserialize)]
struct AgentOnly {
    #[serde(default)]
    volumes: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
}

impl AgentOnly {
    /// The list in `template`'s annotation. A template without one, or with
    /// one that does not parse, gets the list Cosmos's template needed before
    /// it carried the annotation, for one more release.
    fn of(template: &Value) -> Self {
        let annotation = &template["metadata"]["annotations"][AGENT_ONLY_ANNOTATION];
        match annotation.as_str().map(serde_json::from_str) {
            Some(Ok(listed)) => listed,
            Some(Err(e)) => {
                warn!("sandbox template: {AGENT_ONLY_ANNOTATION} does not parse ({e}); runs drop the agent's coder volume, OPENCODE_* and VIOLET_API_KEY");
                Self::before_the_annotation()
            }
            None => {
                warn!("sandbox template: no {AGENT_ONLY_ANNOTATION}; runs drop the agent's coder volume, OPENCODE_* and VIOLET_API_KEY until the next release");
                Self::before_the_annotation()
            }
        }
    }

    fn before_the_annotation() -> Self {
        Self {
            volumes: vec!["coder".into()],
            env: vec!["OPENCODE_*".into(), "VIOLET_API_KEY".into()],
        }
    }

    fn drops_env(&self, name: &str) -> bool {
        self.env
            .iter()
            .any(|listed| match listed.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => name == listed,
            })
    }
}

/// The template's read-only GitLab credentials (`ferris-generation-auth`),
/// which the entrypoint uses only to fetch the ref from `CI_PROJECT_URL`.
const GIT_CREDENTIALS: &[&str] = &["FERRIS_GIT_USER", "FERRIS_GIT_TOKEN"];

/// Removes `agent_only` from a run's pod spec.
fn drop_agent_only(spec: &mut Value, agent_only: &AgentOnly) {
    let listed = |item: &Value| {
        agent_only
            .volumes
            .iter()
            .any(|volume| item["name"] == volume.as_str())
    };
    for list in ["initContainers", "volumes"] {
        if let Some(items) = spec[list].as_array_mut() {
            items.retain(|item| !listed(item));
        }
    }
    if let Some(containers) = spec["containers"].as_array_mut() {
        for container in containers {
            if let Some(mounts) = container["volumeMounts"].as_array_mut() {
                mounts.retain(|mount| !listed(mount));
            }
        }
    }
    drop_env(spec, |name| agent_only.drops_env(name));
}

/// Removes from every container and init container of `spec` the
/// environment variables whose name `dropped` matches.
fn drop_env(spec: &mut Value, dropped: impl Fn(&str) -> bool) {
    for list in ["initContainers", "containers"] {
        if let Some(containers) = spec[list].as_array_mut() {
            for container in containers {
                if let Some(env) = container["env"].as_array_mut() {
                    env.retain(|e| !dropped(e["name"].as_str().unwrap_or_default()));
                }
            }
        }
    }
}

/// Body of `POST /api/sandboxes`.
#[derive(Debug, Clone, Deserialize)]
pub struct SandboxRequest {
    /// The CI job whose warm image the sandbox starts from.
    pub job: String,
    /// The repository, as CI names it (`CI_PROJECT_URL`).
    pub repo: String,
    /// The branch or commit the sandbox checks out.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The harness run the sandbox serves; a label value.
    pub run_id: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// Makes the sandbox a run: the pod execs this once warm and ends.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Where the pod fetches `ref` from instead of `repo`, such as the
    /// Radicle CI node's `git://` endpoint.
    #[serde(default)]
    pub git_url: Option<String>,
}

impl SandboxRequest {
    /// Why the request cannot become a pod, if it cannot.
    pub fn invalid(&self) -> Option<&'static str> {
        let safe = |s: &str, extra: &[char]| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c) || extra.contains(&c))
        };
        if self.job.is_empty() || self.job.len() > 200 || !safe(&self.job, &[':', ' ', '/']) {
            return Some("job must be a CI job name");
        }
        if !self.repo.starts_with("https://") || self.repo.len() > 300 || self.repo.contains(' ') {
            return Some("repo must be an https URL");
        }
        if let Some(url) = &self.git_url {
            let scheme = url.starts_with("git://") || url.starts_with("https://");
            if !scheme || url.len() > 300 || url.contains(char::is_whitespace) {
                return Some("git_url must be a git:// or https:// URL");
            }
        }
        if self.git_ref.is_empty()
            || self.git_ref.len() > 200
            || self.git_ref.starts_with('-')
            || self.git_ref.contains("..")
            || !safe(&self.git_ref, &['/'])
        {
            return Some("ref must be a branch name or a commit");
        }
        let edges_alphanumeric = self.run_id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && self.run_id.ends_with(|c: char| c.is_ascii_alphanumeric());
        if self.run_id.len() > 63 || !edges_alphanumeric || !safe(&self.run_id, &[]) {
            return Some("run_id must be a Kubernetes label value");
        }
        if let Some(command) = &self.command {
            if command.is_empty()
                || command.len() > 64
                || command.iter().any(|a| a.len() > 4096 || a.contains('\0'))
            {
                return Some("command must be 1-64 arguments of up to 4096 bytes");
            }
        }
        None
    }
}

/// Where a sandbox is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxState {
    /// Waiting for a node or pulling its image.
    Pending,
    /// Running, restoring the Bazel server: not ready yet.
    Warming,
    /// Its readiness probe passes: the endpoint serves.
    Ready,
    /// Being deleted.
    Stopping,
    /// A run whose command exited 0.
    Succeeded,
    /// Stopped: a run that failed, an agent that ended, or past its TTL.
    Failed,
}

/// Why a sandbox ended, or is ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// Its container ended by itself: `exit_code` is the command's.
    Command,
    /// The cluster took the pod away: an eviction, a preemption, or a kubelet
    /// that shut down, ran short of memory or disk, or refused the pod.
    Evicted,
    /// Its node went away or stopped reporting.
    NodeLost,
    /// Its container was killed for using more memory than its limit.
    Oom,
    /// It ran past its TTL.
    Deadline,
    /// Its container could not start.
    StartError,
    /// `DELETE` was called on it.
    Cancelled,
}

/// What took a pod away while it ran, and when.
struct Interruption {
    cause: Cause,
    at: Option<DateTime<Utc>>,
}

impl Interruption {
    /// The earliest of `pod`'s `DELETE` and its `DisruptionTarget`.
    fn of_pod(pod: &Value) -> Option<Self> {
        let cancelled = pod["metadata"]["annotations"][CANCELLED_ANNOTATION]
            .as_str()
            .map(|at| Self {
                cause: Cause::Cancelled,
                at: instant(at),
            });
        let disrupted = pod["status"]["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["type"] == "DisruptionTarget" && c["status"] == "True")
            .map(|c| Self {
                cause: match c["reason"].as_str() {
                    Some("DeletionByTaintManager" | "DeletionByPodGC") => Cause::NodeLost,
                    _ => Cause::Evicted,
                },
                at: c["lastTransitionTime"].as_str().and_then(instant),
            });
        match (cancelled, disrupted) {
            (Some(a), Some(b)) => {
                let first = b.at.is_some_and(|b| a.at.is_none_or(|a| b < a));
                Some(if first { b } else { a })
            }
            (a, b) => a.or(b),
        }
    }

    /// Whether a container that ended with `terminated` did so by itself,
    /// before this came: it counts as interrupted when it ended later, when nobody
    /// knows, or in the same second with another exit code than 0, as the
    /// SIGTERM of an eviction makes it. Kubernetes times have whole seconds.
    fn spared(&self, terminated: &Value) -> bool {
        let ended = terminated["finishedAt"].as_str().and_then(instant);
        match (ended, self.at) {
            (Some(ended), Some(at)) if ended.timestamp() == at.timestamp() => {
                terminated["exitCode"] == 0
            }
            (Some(ended), Some(at)) => ended < at,
            _ => false,
        }
    }
}

fn instant(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// Why `pod` ended or is ending, when its status says, and whether its
/// container ended by itself.
fn ending(pod: &Value) -> (Option<Cause>, bool) {
    let status = &pod["status"];
    let terminated = &status["containerStatuses"][0]["state"]["terminated"];
    let interruption = Interruption::of_pod(pod);
    if let Some(interruption) = &interruption {
        if terminated.is_null() || !interruption.spared(terminated) {
            return (Some(interruption.cause), false);
        }
    }
    let cause = match (status["reason"].as_str(), terminated["reason"].as_str()) {
        (Some("DeadlineExceeded"), _) => Some(Cause::Deadline),
        (_, Some("OOMKilled")) => Some(Cause::Oom),
        (_, Some("StartError" | "ContainerCannotRun")) => Some(Cause::StartError),
        (_, Some("ContainerStatusUnknown")) => Some(Cause::NodeLost),
        (Some("NodeLost"), _) => Some(Cause::NodeLost),
        (
            Some(
                "Evicted"
                | "Terminated"
                | "Shutdown"
                | "NodeShutdown"
                | "NodeAffinity"
                | "OutOfcpu"
                | "OutOfmemory"
                | "OutOfpods"
                | "UnexpectedAdmissionError",
            ),
            None,
        ) => Some(Cause::Evicted),
        _ if !terminated.is_null() => Some(Cause::Command),
        _ => None,
    };
    (cause, !terminated.is_null())
}

/// A sandbox, as the API answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sandbox {
    pub id: String,
    pub state: SandboxState,
    /// `http://<pod IP>:<port>`, once `ready`.
    pub endpoint: Option<String>,
    pub node: Option<String>,
    pub job: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub run_id: String,
    pub owner: String,
    pub expires_at: Option<String>,
    /// Why it is still pending or why it failed, when Kubernetes says.
    pub reason: Option<String>,
    /// Why it ended or is stopping, when its pod's status says.
    pub cause: Option<Cause>,
    /// Whether it is a run (the request had a `command`).
    pub run: bool,
    /// The exit code of the sandbox's container, once it ended.
    pub exit_code: Option<i32>,
    /// When that container started, if it did.
    pub started_at: Option<String>,
    /// When that container ended.
    pub finished_at: Option<String>,
    /// Whether its pod is already being deleted.
    #[serde(skip)]
    deleting: bool,
}

impl Sandbox {
    /// The sandbox `pod` is, serving on `port`.
    pub fn of_pod(pod: &Value, port: u16) -> Self {
        let text = |v: &Value| v.as_str().map(String::from);
        let metadata = &pod["metadata"];
        let status = &pod["status"];
        let container = &status["containerStatuses"][0];
        let run = metadata["annotations"][MODE_ANNOTATION] == RUN_MODE;
        let ready = status["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c["type"] == "Ready" && c["status"] == "True");
        let deleting = metadata["deletionTimestamp"].is_string();
        let (cause, ended) = ending(pod);
        let state = if deleting && run && ended {
            if container["state"]["terminated"]["exitCode"] == 0 {
                SandboxState::Succeeded
            } else {
                SandboxState::Failed
            }
        } else if deleting {
            SandboxState::Stopping
        } else {
            match status["phase"].as_str() {
                Some("Running") if ready => SandboxState::Ready,
                Some("Running") => SandboxState::Warming,
                Some("Succeeded") if run => SandboxState::Succeeded,
                Some("Succeeded" | "Failed") => SandboxState::Failed,
                _ => SandboxState::Pending,
            }
        };
        let reason = text(&container["state"]["waiting"]["reason"])
            .or_else(|| text(&container["state"]["terminated"]["reason"]))
            .or_else(|| text(&status["reason"]))
            .or_else(|| {
                status["conditions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|c| c["type"] == "PodScheduled" && c["status"] == "False")
                    .and_then(|c| text(&c["reason"]))
            });
        let endpoint = (state == SandboxState::Ready)
            .then(|| text(&status["podIP"]))
            .flatten()
            .map(|ip| {
                if ip.contains(':') {
                    format!("http://[{ip}]:{port}")
                } else {
                    format!("http://{ip}:{port}")
                }
            });
        let annotation = |key: &str| text(&metadata["annotations"][key]).unwrap_or_default();
        Self {
            id: text(&metadata["name"]).unwrap_or_default(),
            state,
            endpoint,
            node: text(&pod["spec"]["nodeName"]),
            job: annotation(JOB_ANNOTATION),
            git_ref: annotation(REF_ANNOTATION),
            run_id: text(&metadata["labels"][RUN_LABEL]).unwrap_or_default(),
            owner: annotation(OWNER_ANNOTATION),
            expires_at: text(&metadata["annotations"][EXPIRES_ANNOTATION]),
            reason: match state {
                SandboxState::Ready
                | SandboxState::Warming
                | SandboxState::Stopping
                | SandboxState::Succeeded => None,
                SandboxState::Pending | SandboxState::Failed => reason,
            },
            cause: match state {
                SandboxState::Stopping | SandboxState::Succeeded | SandboxState::Failed => cause,
                SandboxState::Pending | SandboxState::Warming | SandboxState::Ready => None,
            },
            run,
            exit_code: container["state"]["terminated"]["exitCode"]
                .as_i64()
                .and_then(|code| i32::try_from(code).ok()),
            started_at: text(&container["state"]["running"]["startedAt"])
                .or_else(|| text(&container["state"]["terminated"]["startedAt"])),
            finished_at: text(&container["state"]["terminated"]["finishedAt"]),
            deleting,
        }
    }

    fn running(&self) -> bool {
        matches!(
            self.state,
            SandboxState::Pending | SandboxState::Warming | SandboxState::Ready
        )
    }

    /// Whether the leader may delete it at `now`: it stopped, nobody deleted
    /// it yet and, for a run, it ended at least `retention` ago (or when,
    /// Kubernetes no longer says).
    fn reapable(&self, now: DateTime<Utc>, retention: Duration) -> bool {
        if self.deleting || !matches!(self.state, SandboxState::Failed | SandboxState::Succeeded) {
            return false;
        }
        if !self.run {
            return true;
        }
        let ended = self
            .finished_at
            .as_deref()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok());
        ended.is_none_or(|at| {
            now.signed_duration_since(at)
                .to_std()
                .is_ok_and(|age| age >= retention)
        })
    }
}

/// Why a sandbox call failed, as the API answers it.
#[derive(Debug)]
pub enum SandboxError {
    Invalid(&'static str),
    NotFound,
    Full(usize),
    Kubernetes(anyhow::Error),
}

/// The sandboxes of this server's namespace, through the Kubernetes API.
pub struct Sandboxes {
    config: SandboxConfig,
    kube: Kube,
    creating: tokio::sync::Mutex<()>,
}

/// Whose sandboxes a call reaches: one owner's, or everyone's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach<'a> {
    Owner(&'a str),
    Everyone,
}

impl Reach<'_> {
    fn reaches(&self, sandbox: &Sandbox) -> bool {
        match self {
            Reach::Owner(owner) => sandbox.owner == *owner,
            Reach::Everyone => true,
        }
    }
}

impl Sandboxes {
    pub fn new(config: SandboxConfig, kube: Kube) -> Self {
        Self {
            config,
            kube,
            creating: tokio::sync::Mutex::new(()),
        }
    }

    pub fn open(&self) -> bool {
        self.config.open
    }

    fn pods_path(&self) -> String {
        format!("/api/v1/namespaces/{}/pods", self.config.namespace)
    }

    /// The sandboxes `reach` covers, or those of the run `run_id`.
    pub async fn list(
        &self,
        run_id: Option<&str>,
        reach: Reach<'_>,
    ) -> Result<Vec<Sandbox>, SandboxError> {
        Ok(self
            .all(run_id)
            .await?
            .into_iter()
            .filter(|sandbox| reach.reaches(sandbox))
            .collect())
    }

    /// Every sandbox pod, or those of the run `run_id`.
    async fn all(&self, run_id: Option<&str>) -> Result<Vec<Sandbox>, SandboxError> {
        let mut selector = format!("{COMPONENT_LABEL}={COMPONENT}");
        if let Some(run) = run_id {
            selector.push_str(&format!(",{RUN_LABEL}={run}"));
        }
        let path = format!(
            "{}?labelSelector={}",
            self.pods_path(),
            selector
                .replace('/', "%2F")
                .replace(',', "%2C")
                .replace('=', "%3D")
        );
        let (status, body) = self
            .kube
            .call(Method::GET, &path, None)
            .await
            .map_err(SandboxError::Kubernetes)?;
        if status != StatusCode::OK {
            return Err(SandboxError::Kubernetes(anyhow::anyhow!(
                "GET pods: {status} {body}"
            )));
        }
        Ok(body["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|pod| Sandbox::of_pod(pod, self.config.port))
            .collect())
    }

    /// Starts a sandbox for `request` on behalf of `owner`.
    pub async fn create(
        &self,
        request: &SandboxRequest,
        owner: &str,
    ) -> Result<Sandbox, SandboxError> {
        if let Some(why) = request.invalid() {
            return Err(SandboxError::Invalid(why));
        }
        let _one_at_a_time = self.creating.lock().await;
        let running = self.all(None).await?.iter().filter(|s| s.running()).count();
        if running >= self.config.max {
            return Err(SandboxError::Full(self.config.max));
        }
        let template =
            rbe_kube::read_pod_template(&self.config.template).map_err(SandboxError::Kubernetes)?;
        let pod = self.config.pod_for(&template, request, owner, Utc::now());
        let (status, body) = self
            .kube
            .call(
                Method::POST,
                &self.pods_path(),
                Some(("application/json", pod)),
            )
            .await
            .map_err(SandboxError::Kubernetes)?;
        if status != StatusCode::CREATED {
            return Err(SandboxError::Kubernetes(anyhow::anyhow!(
                "POST pod: {status} {body}"
            )));
        }
        let sandbox = Sandbox::of_pod(&body, self.config.port);
        info!(
            "sandbox {} for {owner}: {} at {} (run {})",
            sandbox.id, request.job, request.git_ref, request.run_id
        );
        Ok(sandbox)
    }

    /// The sandbox `id`; any other pod, or one `reach` does not cover, is
    /// [`SandboxError::NotFound`], so another owner's cannot be told from a
    /// missing one.
    pub async fn get(&self, id: &str, reach: Reach<'_>) -> Result<Sandbox, SandboxError> {
        let pod = self.pod(id, reach).await?;
        Ok(Sandbox::of_pod(&pod, self.config.port))
    }

    async fn pod(&self, id: &str, reach: Reach<'_>) -> Result<Value, SandboxError> {
        let pod = self.any_pod(id).await?;
        if !reach.reaches(&Sandbox::of_pod(&pod, self.config.port)) {
            return Err(SandboxError::NotFound);
        }
        Ok(pod)
    }

    async fn any_pod(&self, id: &str) -> Result<Value, SandboxError> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(SandboxError::NotFound);
        }
        let (status, pod) = self
            .kube
            .call(Method::GET, &format!("{}/{id}", self.pods_path()), None)
            .await
            .map_err(SandboxError::Kubernetes)?;
        match status {
            StatusCode::OK if pod["metadata"]["labels"][COMPONENT_LABEL] == COMPONENT => Ok(pod),
            StatusCode::OK | StatusCode::NOT_FOUND => Err(SandboxError::NotFound),
            _ => Err(SandboxError::Kubernetes(anyhow::anyhow!(
                "GET pod {id}: {status} {pod}"
            ))),
        }
    }

    /// The output of the sandbox `id`'s container, its last
    /// [`LOG_LIMIT_BYTES`] at most, while its pod exists.
    pub async fn log(&self, id: &str, reach: Reach<'_>) -> Result<String, SandboxError> {
        let pod = self.pod(id, reach).await?;
        let container = pod["spec"]["containers"][0]["name"]
            .as_str()
            .unwrap_or_default();
        let path = format!(
            "{}/{id}/log?container={container}&limitBytes={LOG_LIMIT_BYTES}",
            self.pods_path()
        );
        let (status, body) = self
            .kube
            .text(&path)
            .await
            .map_err(SandboxError::Kubernetes)?;
        match status {
            StatusCode::OK => Ok(body),
            StatusCode::NOT_FOUND => Err(SandboxError::NotFound),
            _ => Err(SandboxError::Kubernetes(anyhow::anyhow!(
                "GET pod {id} log: {status} {body}"
            ))),
        }
    }

    /// Deletes the sandbox `id` for its caller: the pod says so first, as it
    /// stays a while and its caller must tell this from an eviction. A pod
    /// that cannot be marked is deleted all the same.
    pub async fn delete(&self, id: &str, reach: Reach<'_>) -> Result<(), SandboxError> {
        self.pod(id, reach).await?;
        let patch =
            json!({"metadata": {"annotations": {CANCELLED_ANNOTATION: Utc::now().to_rfc3339()}}});
        match self
            .kube
            .call(
                Method::PATCH,
                &format!("{}/{id}", self.pods_path()),
                Some(("application/merge-patch+json", patch)),
            )
            .await
        {
            Ok((status, _)) if status.is_success() || status == StatusCode::NOT_FOUND => {}
            Ok((status, body)) => warn!("sandbox {id}: marking it cancelled: {status} {body}"),
            Err(e) => warn!("sandbox {id}: marking it cancelled: {e:#}"),
        }
        self.remove(id).await
    }

    /// Deletes the pod `id`, only if it is a sandbox.
    async fn remove(&self, id: &str) -> Result<(), SandboxError> {
        self.any_pod(id).await?;
        let (status, body) = self
            .kube
            .call(Method::DELETE, &format!("{}/{id}", self.pods_path()), None)
            .await
            .map_err(SandboxError::Kubernetes)?;
        match status {
            StatusCode::OK | StatusCode::ACCEPTED => Ok(()),
            StatusCode::NOT_FOUND => Err(SandboxError::NotFound),
            _ => Err(SandboxError::Kubernetes(anyhow::anyhow!(
                "DELETE pod {id}: {status} {body}"
            ))),
        }
    }
}

/// Deletes the sandboxes that stopped, every minute while this replica
/// leads.
pub async fn reap(sandboxes: std::sync::Arc<Sandboxes>, role: Role) {
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if !role.is_leader() {
            continue;
        }
        let now = Utc::now();
        let retention = sandboxes.config.run_retention;
        let stopped = match sandboxes.list(None, Reach::Everyone).await {
            Ok(all) => all.into_iter().filter(|s| s.reapable(now, retention)),
            Err(e) => {
                warn!("sandboxes: {e:?}");
                continue;
            }
        };
        for sandbox in stopped.collect::<Vec<_>>() {
            match sandboxes.remove(&sandbox.id).await {
                Ok(()) => info!(
                    "sandbox {} stopped ({}): deleted",
                    sandbox.id,
                    sandbox.reason.as_deref().unwrap_or("finished")
                ),
                Err(e) => warn!("sandbox {}: {e:?}", sandbox.id),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake;

    fn config() -> SandboxConfig {
        SandboxConfig {
            namespace: "gitlab".into(),
            template: PathBuf::new(),
            max: 2,
            default_ttl: Duration::from_secs(3600),
            max_ttl: Duration::from_secs(4 * 3600),
            port: 4096,
            run_retention: Duration::from_secs(600),
            open: false,
            run_placement: None,
        }
    }

    fn request() -> SandboxRequest {
        SandboxRequest {
            job: "quality:build".into(),
            repo: "https://git.example.com/acme/monorepo".into(),
            git_ref: "coder/RH-26".into(),
            run_id: "run-42".into(),
            ttl_secs: None,
            command: None,
            git_url: None,
        }
    }

    fn template() -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"labels": {"app": "ferris-sandbox"}},
            "spec": {
                "initContainers": [{"name": "coder", "image": "coder"}],
                "volumes": [{"name": "coder", "emptyDir": {}}, {"name": "scratch", "emptyDir": {}}],
                "containers": [{
                    "name": "sandbox",
                    "args": ["/bin/bash", "/opt/ferris-sandbox/agent.sh"],
                    "readinessProbe": {"exec": {"command": ["true"]}},
                    "volumeMounts": [{"name": "coder", "mountPath": "/app"}, {"name": "scratch", "mountPath": "/scratch"}],
                    "env": [
                        {"name": "CI_JOB_NAME", "value": "stale"},
                        {"name": "LANG", "value": "C.UTF-8"},
                        {"name": "FERRIS_CI_TOKEN", "value": "sandbox"},
                        {"name": "OPENCODE_SERVER_PASSWORD", "value": "agent-password"},
                        {"name": "VIOLET_API_KEY", "value": "model-key"},
                        {"name": "FERRIS_GIT_USER", "valueFrom": {"secretKeyRef": {"name": "ferris-generation-auth", "key": "username"}}},
                        {"name": "FERRIS_GIT_TOKEN", "valueFrom": {"secretKeyRef": {"name": "ferris-generation-auth", "key": "token"}}}
                    ]
                }]
            }
        })
    }

    #[test]
    fn the_pod_carries_the_request_the_deadline_and_the_template() {
        let now = DateTime::parse_from_rfc3339("2026-11-11T05:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let pod = config().pod_for(&template(), &request(), "keycloak:coder", now);
        assert_eq!(pod["metadata"]["generateName"], "ferris-sandbox-");
        assert_eq!(pod["metadata"]["labels"]["app"], "ferris-sandbox");
        assert_eq!(pod["metadata"]["labels"][COMPONENT_LABEL], COMPONENT);
        assert_eq!(pod["metadata"]["labels"][RUN_LABEL], "run-42");
        assert_eq!(
            pod["metadata"]["annotations"][EXPIRES_ANNOTATION],
            "2026-11-11T06:00:00+00:00"
        );
        assert_eq!(
            pod["metadata"]["annotations"][OWNER_ANNOTATION],
            "keycloak:coder"
        );
        assert_eq!(pod["spec"]["activeDeadlineSeconds"], 3600);
        assert_eq!(pod["spec"]["restartPolicy"], "Never");
        let env = pod["spec"]["containers"][0]["env"].as_array().unwrap();
        let value = |name: &str| {
            let values: Vec<_> = env.iter().filter(|e| e["name"] == name).collect();
            assert_eq!(values.len(), 1, "{name} once");
            values[0]["value"].as_str().unwrap().to_string()
        };
        assert_eq!(value("CI_JOB_NAME"), "quality:build");
        assert_eq!(value("JOB_NAME"), "quality:build");
        assert_eq!(
            value("CI_PROJECT_URL"),
            "https://git.example.com/acme/monorepo"
        );
        assert_eq!(value("REPO_URL"), value("CI_PROJECT_URL"));
        assert_eq!(value("FERRIS_SANDBOX_REF"), "coder/RH-26");
        assert_eq!(value("FERRIS_SANDBOX_RUN"), "run-42");
        assert!(env.iter().all(|e| e["name"] != "FERRIS_SANDBOX_GIT_URL"));
        assert_eq!(value("LANG"), "C.UTF-8");
    }

    #[test]
    fn the_ttl_stays_between_a_minute_and_the_maximum() {
        let config = config();
        assert_eq!(config.ttl(None), Duration::from_secs(3600));
        assert_eq!(config.ttl(Some(5)), MIN_TTL);
        assert_eq!(config.ttl(Some(900)), Duration::from_secs(900));
        assert_eq!(config.ttl(Some(99_999)), Duration::from_secs(4 * 3600));
    }

    #[test]
    fn requests_that_would_not_make_a_safe_pod_are_refused() {
        assert_eq!(request().invalid(), None);
        let with = |change: fn(&mut SandboxRequest)| {
            let mut r = request();
            change(&mut r);
            r.invalid()
        };
        assert!(with(|r| r.job.clear()).is_some());
        assert!(with(|r| r.job = "a\nb".into()).is_some());
        assert!(with(|r| r.repo = "http://insecure".into()).is_some());
        assert!(with(|r| r.git_ref = "--upload-pack=x".into()).is_some());
        assert!(with(|r| r.git_ref = "a/../b".into()).is_some());
        assert!(with(|r| r.git_ref = "a;rm".into()).is_some());
        assert!(with(|r| r.run_id = "-run".into()).is_some());
        assert!(with(|r| r.run_id = "x".repeat(64)).is_some());
        assert!(with(|r| r.run_id = "a,b=c".into()).is_some());
        assert_eq!(with(|r| r.git_ref = "3b76a6632".into()), None);
        assert!(with(|r| r.command = Some(vec![])).is_some());
        assert!(with(|r| r.command = Some(vec!["a\0b".into()])).is_some());
        assert!(with(|r| r.command = Some(vec!["x".into(); 65])).is_some());
        assert_eq!(
            with(|r| r.command = Some(vec!["bazel".into(), "aspect".into(), "build".into()])),
            None
        );
    }

    #[test]
    fn a_git_url_is_where_the_pod_fetches_and_repo_stays_the_identity() {
        let mut from_radicle = request();
        from_radicle.git_url =
            Some("git://radicle-ci.radicle.svc.cluster.local/z4B9yQAAPALKvH4CQ7DiQbmbZXXqE".into());
        assert_eq!(from_radicle.invalid(), None);
        let pod = config().pod_for(&template(), &from_radicle, "keycloak:ci", Utc::now());
        let env = pod["spec"]["containers"][0]["env"].as_array().unwrap();
        let value = |name: &str| {
            env.iter()
                .find(|e| e["name"] == name)
                .map(|e| e["value"].clone())
        };
        assert_eq!(
            value("FERRIS_SANDBOX_GIT_URL"),
            Some(json!(
                "git://radicle-ci.radicle.svc.cluster.local/z4B9yQAAPALKvH4CQ7DiQbmbZXXqE"
            ))
        );
        assert_eq!(
            value("CI_PROJECT_URL"),
            Some(json!("https://git.example.com/acme/monorepo"))
        );
        for bad in [
            "ssh://host/repo",
            "file:///etc",
            "git://host/a b",
            "--upload-pack=x",
        ] {
            from_radicle.git_url = Some(bad.into());
            assert!(from_radicle.invalid().is_some(), "{bad}");
        }
    }

    #[test]
    fn a_run_execs_its_command_without_the_agent_probe() {
        let now = Utc::now();
        let agent = config().pod_for(&template(), &request(), "keycloak:coder", now);
        assert_eq!(
            agent["spec"]["containers"][0]["args"],
            json!(["/bin/bash", "/opt/ferris-sandbox/agent.sh"])
        );
        assert!(agent["spec"]["containers"][0]["readinessProbe"].is_object());
        assert!(agent["metadata"]["annotations"][MODE_ANNOTATION].is_null());

        let mut run = request();
        run.command = Some(vec!["bazel".into(), "aspect".into(), "build".into()]);
        let pod = config().pod_for(&template(), &run, "keycloak:ci", now);
        let container = &pod["spec"]["containers"][0];
        assert_eq!(container["args"], json!(["bazel", "aspect", "build"]));
        assert!(container["readinessProbe"].is_null());
        assert_eq!(pod["metadata"]["annotations"][MODE_ANNOTATION], RUN_MODE);
    }

    #[test]
    fn a_run_drops_what_the_templates_annotation_lists() {
        let mut template = template();
        template["metadata"]["annotations"] = json!({
            AGENT_ONLY_ANNOTATION: r#"{"volumes": ["scratch"], "env": ["LANG", "FERRIS_*"]}"#
        });
        let mut run = request();
        run.command = Some(vec!["bazel".into(), "test".into()]);
        let pod = config().pod_for(&template, &run, "keycloak:ci", Utc::now());
        let spec = &pod["spec"];
        let names = |list: &Value| -> Vec<String> {
            list.as_array()
                .into_iter()
                .flatten()
                .map(|item| item["name"].as_str().unwrap_or_default().to_string())
                .collect()
        };
        assert_eq!(names(&spec["volumes"]), ["coder"]);
        assert_eq!(names(&spec["containers"][0]["volumeMounts"]), ["coder"]);
        let env = names(&spec["containers"][0]["env"]);
        assert!(!env.contains(&"LANG".to_string()));
        assert!(!env.contains(&"FERRIS_CI_TOKEN".to_string()));
        assert!(env.contains(&"OPENCODE_SERVER_PASSWORD".to_string()));
        assert!(env.contains(&"VIOLET_API_KEY".to_string()));
    }

    #[test]
    fn a_template_without_the_annotation_keeps_the_list_of_before() {
        assert_eq!(
            AgentOnly::of(&template()),
            AgentOnly::before_the_annotation()
        );
        let mut garbled = template();
        garbled["metadata"]["annotations"] = json!({AGENT_ONLY_ANNOTATION: "coder"});
        assert_eq!(AgentOnly::of(&garbled), AgentOnly::before_the_annotation());
    }

    #[test]
    fn a_run_carries_none_of_what_only_the_agent_needs() {
        let names = |list: &Value| -> Vec<String> {
            list.as_array()
                .into_iter()
                .flatten()
                .map(|item| item["name"].as_str().unwrap_or_default().to_string())
                .collect()
        };
        let now = Utc::now();
        let agent = config().pod_for(&template(), &request(), "keycloak:coder", now);
        assert_eq!(names(&agent["spec"]["initContainers"]), ["coder"]);
        assert!(names(&agent["spec"]["containers"][0]["env"])
            .contains(&"OPENCODE_SERVER_PASSWORD".to_string()));

        let mut run = request();
        run.command = Some(vec!["bazel".into(), "test".into()]);
        let pod = config().pod_for(&template(), &run, "keycloak:ci", now);
        let spec = &pod["spec"];
        assert!(names(&spec["initContainers"]).is_empty());
        assert_eq!(names(&spec["volumes"]), ["scratch"]);
        assert_eq!(names(&spec["containers"][0]["volumeMounts"]), ["scratch"]);
        let env = names(&spec["containers"][0]["env"]);
        assert!(!env.contains(&"OPENCODE_SERVER_PASSWORD".to_string()));
        assert!(!env.contains(&"VIOLET_API_KEY".to_string()));
        assert!(env.contains(&"FERRIS_CI_TOKEN".to_string()));
        assert!(env.contains(&"LANG".to_string()));
    }

    #[test]
    fn a_run_that_fetches_from_its_own_git_url_carries_no_gitlab_credentials() {
        let env = |pod: &Value| -> Vec<String> {
            pod["spec"]["containers"][0]["env"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| e["name"].as_str().unwrap_or_default().to_string())
                .collect()
        };
        let has_credentials = |pod: &Value| {
            let names = env(pod);
            GIT_CREDENTIALS
                .iter()
                .all(|name| names.contains(&name.to_string()))
        };
        let now = Utc::now();

        let mut from_radicle = request();
        from_radicle.command = Some(vec!["git".into(), "log".into()]);
        from_radicle.git_url = Some("git://seed.example/z3abc.git".into());
        let run = config().pod_for(&template(), &from_radicle, "keycloak:ferris-ci", now);
        assert!(GIT_CREDENTIALS
            .iter()
            .all(|name| !env(&run).contains(&name.to_string())));
        assert!(env(&run).contains(&"FERRIS_SANDBOX_GIT_URL".to_string()));
        assert!(env(&run).contains(&"FERRIS_CI_TOKEN".to_string()));

        let mut from_gitlab = request();
        from_gitlab.command = Some(vec!["git".into(), "log".into()]);
        let run = config().pod_for(&template(), &from_gitlab, "keycloak:ci", now);
        assert!(
            has_credentials(&run),
            "a fetch from CI_PROJECT_URL needs them"
        );

        let mut agent_request = from_radicle.clone();
        agent_request.command = None;
        let agent = config().pod_for(&template(), &agent_request, "keycloak:coder", now);
        assert!(has_credentials(&agent), "an agent fetches with them");
    }

    #[test]
    fn a_run_goes_to_the_ci_nodes_as_a_ci_job_pod_and_an_agent_stays() {
        let env = |key: &str| {
            match key {
                "FERRIS_SANDBOX_RUN_NODE_SELECTOR" => {
                    Some("workload=ci-ephemeral, kubernetes.io/arch=arm64")
                }
                "FERRIS_SANDBOX_RUN_TOLERATIONS" => Some("ci-ephemeral"),
                "FERRIS_SANDBOX_RUN_LABELS" => Some("app=gitlab-ci-ephemeral-job"),
                "FERRIS_SANDBOX_RUN_MEMORY" => Some("9Gi"),
                _ => None,
            }
            .map(String::from)
        };
        let placed = SandboxConfig {
            run_placement: RunPlacement::from_env(env),
            ..config()
        };
        let now = Utc::now();
        let mut run = request();
        run.command = Some(vec!["git".into(), "log".into(), "-1".into()]);

        let pod = placed.pod_for(&template(), &run, "keycloak:ferris-ci", now);
        assert_eq!(
            pod["spec"]["nodeSelector"],
            json!({"workload": "ci-ephemeral", "kubernetes.io/arch": "arm64"})
        );
        assert_eq!(
            pod["spec"]["tolerations"],
            json!([{"key": "ci-ephemeral", "operator": "Exists", "effect": "NoSchedule"}])
        );
        assert_eq!(pod["metadata"]["labels"]["app"], "gitlab-ci-ephemeral-job");
        assert_eq!(pod["metadata"]["labels"][RUN_LABEL], run.run_id.as_str());
        assert_eq!(
            pod["spec"]["containers"][0]["resources"]["requests"]["memory"],
            "9Gi"
        );

        let agent = placed.pod_for(&template(), &request(), "keycloak:coder", now);
        assert_eq!(
            agent["spec"]["nodeSelector"],
            template()["spec"]["nodeSelector"]
        );
        assert_eq!(
            agent["metadata"]["labels"]["app"],
            template()["metadata"]["labels"]["app"]
        );

        assert_eq!(RunPlacement::from_env(|_| None), None);
    }

    fn pod(phase: &str, ready: bool) -> Value {
        json!({
            "metadata": {
                "name": "ferris-sandbox-abcde",
                "labels": {COMPONENT_LABEL: COMPONENT, RUN_LABEL: "run-42"},
                "annotations": {JOB_ANNOTATION: "quality:build", REF_ANNOTATION: "main", OWNER_ANNOTATION: "keycloak:coder", EXPIRES_ANNOTATION: "2026-11-11T06:00:00+00:00"}
            },
            "spec": {"nodeName": "ip-192-168-104-137.ec2.internal"},
            "status": {
                "phase": phase,
                "podIP": "192.168.114.228",
                "conditions": [{"type": "Ready", "status": if ready { "True" } else { "False" }}]
            }
        })
    }

    #[test]
    fn a_pod_is_ready_only_once_its_probe_passes() {
        let warming = Sandbox::of_pod(&pod("Running", false), 4096);
        assert_eq!(warming.state, SandboxState::Warming);
        assert_eq!(warming.endpoint, None);
        let ready = Sandbox::of_pod(&pod("Running", true), 4096);
        assert_eq!(ready.state, SandboxState::Ready);
        assert_eq!(
            ready.endpoint.as_deref(),
            Some("http://192.168.114.228:4096")
        );
        assert_eq!(ready.id, "ferris-sandbox-abcde");
        assert_eq!(ready.run_id, "run-42");
        assert_eq!(ready.job, "quality:build");
        assert_eq!(
            ready.node.as_deref(),
            Some("ip-192-168-104-137.ec2.internal")
        );
    }

    #[test]
    fn pending_failed_and_deleted_pods_say_why() {
        let mut pending = pod("Pending", false);
        pending["status"]["conditions"] =
            json!([{"type": "PodScheduled", "status": "False", "reason": "Unschedulable"}]);
        let sandbox = Sandbox::of_pod(&pending, 4096);
        assert_eq!(sandbox.state, SandboxState::Pending);
        assert_eq!(sandbox.reason.as_deref(), Some("Unschedulable"));

        let mut expired = pod("Failed", false);
        expired["status"]["reason"] = json!("DeadlineExceeded");
        let sandbox = Sandbox::of_pod(&expired, 4096);
        assert_eq!(sandbox.state, SandboxState::Failed);
        assert_eq!(sandbox.reason.as_deref(), Some("DeadlineExceeded"));
        assert!(!sandbox.running());

        let mut ended = pod("Succeeded", false);
        ended["status"]["containerStatuses"] = json!([{"state": {"terminated": {"exitCode": 0, "finishedAt": "2026-11-11T05:20:00Z"}}}]);
        let agent = Sandbox::of_pod(&ended, 4096);
        assert_eq!(
            agent.state,
            SandboxState::Failed,
            "an agent that ends failed"
        );
        assert!(!agent.run);

        let mut deleting = pod("Running", true);
        deleting["metadata"]["deletionTimestamp"] = json!("2026-11-11T05:30:00Z");
        let sandbox = Sandbox::of_pod(&deleting, 4096);
        assert_eq!(sandbox.state, SandboxState::Stopping);
        assert_eq!(sandbox.endpoint, None);
    }

    fn run_pod(phase: &str, exit_code: i64, finished_at: &str) -> Value {
        let mut pod = pod(phase, false);
        pod["metadata"]["annotations"][MODE_ANNOTATION] = json!(RUN_MODE);
        pod["status"]["containerStatuses"] = json!([{
            "state": {"terminated": {"exitCode": exit_code, "reason": if exit_code == 0 { "Completed" } else { "Error" }, "finishedAt": finished_at}}
        }]);
        pod
    }

    #[test]
    fn a_run_says_how_it_ended() {
        let passed = Sandbox::of_pod(&run_pod("Succeeded", 0, "2026-11-11T05:20:00Z"), 4096);
        assert_eq!(passed.state, SandboxState::Succeeded);
        assert!(passed.run);
        assert_eq!(passed.exit_code, Some(0));
        assert_eq!(passed.reason, None);
        assert_eq!(passed.finished_at.as_deref(), Some("2026-11-11T05:20:00Z"));

        let broke = Sandbox::of_pod(&run_pod("Failed", 3, "2026-11-11T05:20:00Z"), 4096);
        assert_eq!(broke.state, SandboxState::Failed);
        assert_eq!(broke.exit_code, Some(3));
        assert_eq!(broke.reason.as_deref(), Some("Error"));
    }

    /// `pod` with the `DisruptionTarget` condition `reason` since `at`.
    fn disrupted(mut pod: Value, reason: &str, at: &str) -> Value {
        pod["status"]["conditions"] = json!([{"type": "DisruptionTarget", "status": "True", "reason": reason, "lastTransitionTime": at}]);
        pod
    }

    fn deleting(mut pod: Value) -> Value {
        pod["metadata"]["deletionTimestamp"] = json!("2026-11-11T05:20:10Z");
        pod
    }

    fn cancelled(mut pod: Value, at: &str) -> Value {
        pod["metadata"]["annotations"][CANCELLED_ANNOTATION] = json!(at);
        pod
    }

    fn still_running() -> Value {
        let mut pod = run_pod("Running", 0, "");
        pod["status"]["containerStatuses"] = json!([{"state": {"running": {}}}]);
        pod
    }

    fn ended_for(reason: &str, exit_code: i64) -> Value {
        let mut pod = run_pod("Failed", exit_code, "2026-11-11T05:20:00Z");
        pod["status"]["containerStatuses"][0]["state"]["terminated"]["reason"] = json!(reason);
        pod
    }

    fn rejected(reason: &str) -> Value {
        let mut pod = run_pod("Failed", 0, "");
        pod["status"] = json!({"phase": "Failed", "reason": reason});
        pod
    }

    #[test]
    fn a_run_says_why_it_ended() {
        use SandboxState::{Failed, Ready, Stopping, Succeeded};
        const EVICTION: &str = "EvictionByEvictionAPI";
        let passed = || run_pod("Succeeded", 0, "2026-11-11T05:20:00Z");
        let broke = |code| run_pod("Failed", code, "2026-11-11T05:20:00Z");
        let (before, same, after) = (
            "2026-11-11T05:19:59Z",
            "2026-11-11T05:20:00Z",
            "2026-11-11T05:20:01Z",
        );
        let mut ready = still_running();
        ready["status"]["conditions"] = json!([{"type": "Ready", "status": "True"}]);
        let mut expired = broke(137);
        expired["status"]["reason"] = json!("DeadlineExceeded");
        for (what, pod, state, cause) in [
            ("running", ready, Ready, None),
            ("passed", passed(), Succeeded, Some(Cause::Command)),
            ("exits 3", broke(3), Failed, Some(Cause::Command)),
            (
                "exits 143 by itself",
                broke(143),
                Failed,
                Some(Cause::Command),
            ),
            (
                "out of memory",
                ended_for("OOMKilled", 137),
                Failed,
                Some(Cause::Oom),
            ),
            (
                "cannot start",
                ended_for("StartError", 128),
                Failed,
                Some(Cause::StartError),
            ),
            (
                "status lost",
                ended_for("ContainerStatusUnknown", 137),
                Failed,
                Some(Cause::NodeLost),
            ),
            (
                "past its TTL",
                expired.clone(),
                Failed,
                Some(Cause::Deadline),
            ),
            (
                "past its TTL, evicted later",
                disrupted(expired, EVICTION, after),
                Failed,
                Some(Cause::Deadline),
            ),
            (
                "refused by the kubelet",
                rejected("OutOfcpu"),
                Failed,
                Some(Cause::Evicted),
            ),
            (
                "its node lost",
                rejected("NodeLost"),
                Failed,
                Some(Cause::NodeLost),
            ),
            ("failed, nobody says why", rejected(""), Failed, None),
            (
                "evicted while it runs",
                deleting(disrupted(still_running(), EVICTION, same)),
                Stopping,
                Some(Cause::Evicted),
            ),
            (
                "evicted, container gone",
                deleting(disrupted(broke(143), EVICTION, before)),
                Stopping,
                Some(Cause::Evicted),
            ),
            (
                "evicted, exits 0 a second later",
                deleting(disrupted(passed(), EVICTION, before)),
                Stopping,
                Some(Cause::Evicted),
            ),
            (
                "evicted by the kubelet, not deleted",
                disrupted(broke(137), "TerminationByKubelet", before),
                Failed,
                Some(Cause::Evicted),
            ),
            (
                "evicted in the second it exits 1",
                deleting(disrupted(broke(1), EVICTION, same)),
                Stopping,
                Some(Cause::Evicted),
            ),
            (
                "evicted in the second it exits 0",
                deleting(disrupted(passed(), EVICTION, same)),
                Succeeded,
                Some(Cause::Command),
            ),
            (
                "evicted after it passed",
                deleting(disrupted(passed(), EVICTION, after)),
                Succeeded,
                Some(Cause::Command),
            ),
            (
                "evicted after it failed",
                deleting(disrupted(broke(3), EVICTION, after)),
                Failed,
                Some(Cause::Command),
            ),
            (
                "its node tainted",
                deleting(disrupted(still_running(), "DeletionByTaintManager", same)),
                Stopping,
                Some(Cause::NodeLost),
            ),
            (
                "its node gone",
                deleting(disrupted(still_running(), "DeletionByPodGC", same)),
                Stopping,
                Some(Cause::NodeLost),
            ),
            (
                "preempted",
                deleting(disrupted(still_running(), "PreemptionByScheduler", same)),
                Stopping,
                Some(Cause::Evicted),
            ),
            (
                "deleted by its caller",
                deleting(cancelled(still_running(), same)),
                Stopping,
                Some(Cause::Cancelled),
            ),
            (
                "deleted, killed",
                deleting(cancelled(broke(137), before)),
                Stopping,
                Some(Cause::Cancelled),
            ),
            (
                "deleted after it passed",
                deleting(cancelled(passed(), after)),
                Succeeded,
                Some(Cause::Command),
            ),
            (
                "deleted, then evicted",
                deleting(cancelled(disrupted(still_running(), EVICTION, after), same)),
                Stopping,
                Some(Cause::Cancelled),
            ),
            (
                "evicted, then deleted",
                deleting(cancelled(
                    disrupted(still_running(), EVICTION, before),
                    same,
                )),
                Stopping,
                Some(Cause::Evicted),
            ),
            (
                "deleted behind the API's back",
                deleting(still_running()),
                Stopping,
                None,
            ),
        ] {
            let sandbox = Sandbox::of_pod(&pod, 4096);
            assert_eq!((sandbox.state, sandbox.cause), (state, cause), "{what}");
        }

        let mut agent = deleting(passed());
        agent["metadata"]["annotations"][MODE_ANNOTATION] = Value::Null;
        assert_eq!(
            Sandbox::of_pod(&agent, 4096).state,
            Stopping,
            "an agent being deleted"
        );
    }

    #[test]
    fn the_cause_is_part_of_the_answer() {
        let answer = serde_json::to_value(Sandbox::of_pod(&rejected("NodeLost"), 4096)).unwrap();
        assert_eq!(answer["cause"], "node_lost");
        assert_eq!(answer.get("started_at"), Some(&Value::Null));
        let mut running = still_running();
        running["status"]["containerStatuses"][0]["state"]["running"]["startedAt"] =
            json!("2026-11-11T05:19:00Z");
        let answer = serde_json::to_value(Sandbox::of_pod(&running, 4096)).unwrap();
        assert_eq!(answer["started_at"], "2026-11-11T05:19:00Z");
        let mut ended = run_pod("Failed", 3, "2026-11-11T05:20:00Z");
        ended["status"]["containerStatuses"][0]["state"]["terminated"]["startedAt"] =
            json!("2026-11-11T05:19:00Z");
        let answer = serde_json::to_value(Sandbox::of_pod(&ended, 4096)).unwrap();
        assert_eq!(answer["started_at"], "2026-11-11T05:19:00Z");
        assert!(answer.get("deleting").is_none());
    }

    #[test]
    fn a_run_being_deleted_is_not_deleted_again() {
        let at = DateTime::parse_from_rfc3339("2026-11-11T09:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let gone = deleting(run_pod("Succeeded", 0, "2026-11-11T05:20:00Z"));
        let sandbox = Sandbox::of_pod(&gone, 4096);
        assert_eq!(sandbox.state, SandboxState::Succeeded);
        assert!(!sandbox.reapable(at, Duration::from_secs(600)));
    }

    #[tokio::test]
    async fn a_deleted_sandbox_is_marked_cancelled_first_and_a_reaped_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let (sandboxes, pods) = fake::sandboxes(dir.path(), 8, false).await;
        let cancelled = sandboxes
            .create(&fake::request("run-a"), "keycloak:ci")
            .await
            .unwrap();
        sandboxes
            .delete(&cancelled.id, Reach::Everyone)
            .await
            .unwrap();
        assert_eq!(*pods.1.lock().unwrap(), [cancelled.id]);

        let reaped = sandboxes
            .create(&fake::request("run-b"), "keycloak:ci")
            .await
            .unwrap();
        sandboxes.remove(&reaped.id).await.unwrap();
        assert!(names(&pods).is_empty());
        assert_eq!(pods.1.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_finished_run_stays_for_its_retention_and_an_agent_goes_at_once() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        let retention = Duration::from_secs(600);
        let run = Sandbox::of_pod(&run_pod("Succeeded", 0, "2026-11-11T05:20:00Z"), 4096);
        assert!(!run.reapable(at("2026-11-11T05:25:00Z"), retention));
        assert!(run.reapable(at("2026-11-11T05:30:00Z"), retention));

        let mut expired = pod("Failed", false);
        expired["status"]["reason"] = json!("DeadlineExceeded");
        assert!(Sandbox::of_pod(&expired, 4096).reapable(at("2026-11-11T05:00:00Z"), retention));

        let mut unknown_end = run_pod("Failed", 1, "");
        unknown_end["status"]["containerStatuses"] = json!([]);
        assert!(Sandbox::of_pod(&unknown_end, 4096).reapable(at("2026-11-11T05:00:00Z"), retention));

        assert!(!Sandbox::of_pod(&pod("Running", true), 4096)
            .reapable(at("2026-11-11T09:00:00Z"), retention));
    }

    /// `pod` under `name`.
    fn named(name: &str, mut pod: Value) -> Value {
        pod["metadata"]["name"] = json!(name);
        pod
    }

    fn names(pods: &fake::Pods) -> Vec<String> {
        let pods = pods.0.lock().unwrap();
        pods.iter()
            .map(|p| p["metadata"]["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// Stopped and running sandboxes, after a stopped pod that is not one,
    /// which cannot be deleted.
    fn fill(pods: &fake::Pods) {
        let mut stranger = named("stranger", pod("Failed", false));
        stranger["metadata"]["labels"] = json!({});
        let now = Utc::now().to_rfc3339();
        *pods.0.lock().unwrap() = vec![
            stranger,
            named("expired", pod("Failed", false)),
            named("ready", pod("Running", true)),
            named("just-ended", run_pod("Succeeded", 0, &now)),
            named("long-ended", run_pod("Failed", 1, "2026-01-01T00:00:00Z")),
        ];
    }

    #[tokio::test]
    async fn the_leader_deletes_the_sandboxes_that_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (sandboxes, pods) = fake::sandboxes(dir.path(), 8, false).await;
        fill(&pods);
        let reaper = tokio::spawn(reap(std::sync::Arc::new(sandboxes), Role::standalone()));

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while names(&pods) != ["stranger", "ready", "just-ended"] {
            assert!(
                std::time::Instant::now() < deadline,
                "left: {:?}",
                names(&pods)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!reaper.is_finished());
        reaper.abort();
    }

    #[tokio::test]
    async fn a_standby_deletes_no_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let (sandboxes, pods) = fake::sandboxes(dir.path(), 8, false).await;
        fill(&pods);
        let (_control, role) = Role::new(false);
        let reaper = tokio::spawn(reap(std::sync::Arc::new(sandboxes), role));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(names(&pods).len(), 5);
        assert!(!reaper.is_finished());
        reaper.abort();
    }

    #[tokio::test]
    async fn a_failed_listing_does_not_end_the_reaper() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "token").unwrap();
        let sandboxes = Sandboxes::new(config(), Kube::at(closed, token));
        assert!(sandboxes.list(None, Reach::Everyone).await.is_err());

        let reaper = tokio::spawn(reap(std::sync::Arc::new(sandboxes), Role::standalone()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!reaper.is_finished());
        reaper.abort();
    }

    #[tokio::test]
    async fn creations_at_once_never_pass_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (sandboxes, pods) = fake::sandboxes(dir.path(), 2, false).await;
        let requests: Vec<SandboxRequest> =
            (0..5).map(|i| fake::request(&format!("run-{i}"))).collect();
        let outcomes =
            futures::future::join_all(requests.iter().map(|r| sandboxes.create(r, "keycloak:ci")))
                .await;
        let created = outcomes.iter().filter(|o| o.is_ok()).count();
        let full = outcomes
            .iter()
            .filter(|o| matches!(o, Err(SandboxError::Full(2))))
            .count();
        assert_eq!((created, full), (2, 3));
        assert_eq!(pods.0.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_owner_reaches_only_its_own_sandboxes() {
        let dir = tempfile::tempdir().unwrap();
        let (sandboxes, pods) = fake::sandboxes(dir.path(), 8, false).await;
        let alice = sandboxes
            .create(&fake::request("run-a"), "keycloak:alice")
            .await
            .unwrap();
        let bob = sandboxes
            .create(&fake::request("run-b"), "keycloak:bob")
            .await
            .unwrap();
        let as_alice = Reach::Owner("keycloak:alice");

        let listed = sandboxes.list(None, as_alice).await.unwrap();
        assert_eq!(
            listed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec![alice.id.as_str()]
        );
        assert!(matches!(
            sandboxes.get(&bob.id, as_alice).await,
            Err(SandboxError::NotFound)
        ));
        assert!(matches!(
            sandboxes.log(&bob.id, as_alice).await,
            Err(SandboxError::NotFound)
        ));
        assert!(matches!(
            sandboxes.delete(&bob.id, as_alice).await,
            Err(SandboxError::NotFound)
        ));
        assert_eq!(
            pods.0.lock().unwrap().len(),
            2,
            "bob's sandbox is still there"
        );

        assert_eq!(
            sandboxes.log(&alice.id, as_alice).await.unwrap(),
            format!("log of {}", alice.id)
        );
        assert_eq!(
            sandboxes.list(None, Reach::Everyone).await.unwrap().len(),
            2
        );
        sandboxes.delete(&bob.id, Reach::Everyone).await.unwrap();
        assert_eq!(pods.0.lock().unwrap().len(), 1);
    }
}
