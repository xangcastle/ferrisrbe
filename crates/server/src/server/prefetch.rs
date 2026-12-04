//! Prefetch jobs, enabled by `FERRIS_PREFETCH_JOB_TEMPLATE`.
//!
//! The leader keeps on every CI node (`FERRIS_PREFETCH_NODE_SELECTOR`) the
//! central images the CI jobs `FERRIS_PREFETCH_JOBS` of `FERRIS_PREFETCH_REPO`
//! take, so a job pod finds its image pulled and its dumps decompressed
//! instead of fetching them before the job. An entry `job@key=value,...`
//! goes only to the nodes with those labels, as `deploy@workload=ci-protected`:
//! the jobs of protected branches have nodes of their own, and the nodes of
//! MR jobs never run a deploy. Each node takes the set of images its entries
//! name. Every `FERRIS_PREFETCH_INTERVAL_SECS`
//! it works out which images serve those jobs ([`WarmLeases::image_for`],
//! what `GET /api/warm-images` answers them) and launches a Kubernetes Job
//! pinned to each node that has not taken that set yet, up to
//! `FERRIS_PREFETCH_MAX_JOBS` at once. The job runs `ferris-runner prefetch` with
//! the job names as its arguments; when it succeeds the leader records the
//! set on the node ([`PREFETCHED`]).
//!
//! A new CI node comes up with the taint `FERRIS_PREFETCH_TAINT`
//! (`ferris-generation`), which the leader lifts once a prefetch succeeds
//! there, so job pods only land on nodes that start them warm. Its first
//! prefetch takes one image only, the one most pods waiting for such a node
//! need ([`first_job`]), and the node opens with it; a second one takes the
//! rest. A pod whose image is not there yet pulls it itself. A node still
//! tainted `FERRIS_PREFETCH_TAINT_GRACE_SECS` after it joined has the taint
//! lifted anyway: its job pods then pull the images themselves.
//!
//! The template is a `batch/v1` Job as JSON, read again every round; the
//! leader adds a name, the labels, `nodeName`, the arguments and
//! `REPO_URL`, also as `CI_PROJECT_URL` for a `snapshot` that predates it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tracing::{info, warn};

use rbe_bes::lease::WarmLeases;
use rbe_bes::storage::BesStorage;
use rbe_core::role::Role;
use rbe_core::types::DigestInfo;
use rbe_kube::Kube;

/// The node annotation naming the set of images a prefetch took there.
pub const PREFETCHED: &str = "ferrisrbe.dev/prefetched";
const NODE_LABEL: &str = "ferrisrbe.dev/node";
const IMAGES_LABEL: &str = "ferrisrbe.dev/images";
const COMPONENT_LABEL: &str = "app.kubernetes.io/component";
const COMPONENT: &str = "snapshot-prefetch";
/// Where a pod waiting for a node says which CI job it is: GitLab Runner's
/// annotation, and a sandbox run's.
const JOB_ANNOTATIONS: [&str; 2] = ["job.runner.gitlab.com/name", "ferrisrbe.dev/job"];

/// One entry of `FERRIS_PREFETCH_JOBS`: a CI job, and the node labels it is
/// limited to (`job@key=value,...`); none for every node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchEntry {
    pub job: String,
    pub on: Vec<(String, String)>,
}

impl PrefetchEntry {
    /// `None` for an entry with an empty job or a label that is not `key=value`.
    pub fn parse(entry: &str) -> Option<Self> {
        let (job, on) = match entry.split_once('@') {
            Some((job, labels)) => {
                let on = labels
                    .split(',')
                    .map(|pair| {
                        let (key, value) = pair.split_once('=')?;
                        (!key.is_empty()).then(|| (key.to_string(), value.to_string()))
                    })
                    .collect::<Option<Vec<_>>>()?;
                (job, on)
            }
            None => (entry, Vec::new()),
        };
        (!job.is_empty()).then(|| Self {
            job: job.to_string(),
            on,
        })
    }

    /// Whether a node with `labels` takes this job's image.
    pub fn serves(&self, labels: &HashMap<String, String>) -> bool {
        self.on
            .iter()
            .all(|(key, value)| labels.get(key) == Some(value))
    }
}

/// Prefetch job settings, from the environment.
#[derive(Debug, Clone)]
pub struct PrefetchConfig {
    pub namespace: String,
    pub template: PathBuf,
    pub jobs: Vec<PrefetchEntry>,
    pub repo: String,
    pub node_selector: String,
    pub taint: String,
    pub taint_grace: Duration,
    pub max_jobs: usize,
    pub interval: Duration,
}

impl PrefetchConfig {
    /// `None` unless `FERRIS_PREFETCH_JOB_TEMPLATE` names the job template and
    /// `FERRIS_PREFETCH_JOBS` some CI jobs.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let var = rbe_core::env::non_empty;
        let Some(path) = var("FERRIS_PREFETCH_JOB_TEMPLATE") else {
            return Ok(None);
        };
        let jobs: Vec<PrefetchEntry> = var("FERRIS_PREFETCH_JOBS")
            .unwrap_or_default()
            .split_whitespace()
            .map(|entry| {
                PrefetchEntry::parse(entry).ok_or_else(|| {
                    anyhow::anyhow!(
                        "FERRIS_PREFETCH_JOBS: {entry:?} is not job or job@key=value,..."
                    )
                })
            })
            .collect::<anyhow::Result<_>>()?;
        anyhow::ensure!(!jobs.is_empty(), "FERRIS_PREFETCH_JOBS names no CI job");
        let template = PathBuf::from(&path);
        rbe_kube::read_job_template(&template)?;
        let namespace = rbe_kube::namespace()?;
        let number = rbe_core::env::checked_or::<u64>;
        Ok(Some(Self {
            namespace,
            template,
            jobs,
            repo: var("FERRIS_PREFETCH_REPO").unwrap_or_default(),
            node_selector: var("FERRIS_PREFETCH_NODE_SELECTOR")
                .unwrap_or_else(|| "workload=ci-ephemeral".into()),
            taint: var("FERRIS_PREFETCH_TAINT").unwrap_or_else(|| "ferris-generation".into()),
            taint_grace: Duration::from_secs(number("FERRIS_PREFETCH_TAINT_GRACE_SECS", 900)?),
            max_jobs: number("FERRIS_PREFETCH_MAX_JOBS", 4)? as usize,
            interval: Duration::from_secs(number("FERRIS_PREFETCH_INTERVAL_SECS", 30)?),
        }))
    }

    /// Every CI job named, once each.
    pub fn job_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for entry in &self.jobs {
            if !names.contains(&entry.job) {
                names.push(entry.job.clone());
            }
        }
        names
    }

    /// The CI jobs whose images a node with `labels` takes.
    pub fn jobs_for(&self, labels: &HashMap<String, String>) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for entry in self.jobs.iter().filter(|entry| entry.serves(labels)) {
            if !names.contains(&entry.job) {
                names.push(entry.job.clone());
            }
        }
        names
    }

    /// The Job that takes the images `images` names, those of `jobs`, onto
    /// `node`.
    pub fn job_for(&self, template: &Value, node: &str, images: &str, jobs: &[String]) -> Value {
        let mut job = template.clone();
        job["metadata"]["generateName"] = json!("rbe-prefetch-");
        let label = |labels: &mut Value| {
            if !labels.is_object() {
                *labels = json!({});
            }
            labels[COMPONENT_LABEL] = json!(COMPONENT);
            labels[NODE_LABEL] = json!(node);
            labels[IMAGES_LABEL] = json!(images);
        };
        label(&mut job["metadata"]["labels"]);
        label(&mut job["spec"]["template"]["metadata"]["labels"]);
        job["spec"]["template"]["spec"]["nodeName"] = json!(node);
        let container = &mut job["spec"]["template"]["spec"]["containers"][0];
        container["args"] = json!(jobs);
        if !container["env"].is_array() {
            container["env"] = json!([]);
        }
        if let Some(env) = container["env"].as_array_mut() {
            env.retain(|e| e["name"] != "REPO_URL" && e["name"] != "CI_PROJECT_URL");
            env.push(json!({"name": "REPO_URL", "value": self.repo}));
            env.push(json!({"name": "CI_PROJECT_URL", "value": self.repo}));
        }
        job
    }
}

/// Names a set of images in a label value: the first 16 hex digits of the
/// SHA-256 of their sorted names.
pub fn images_key(images: &[String]) -> String {
    let mut sorted: Vec<&str> = images.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let digest = DigestInfo::from_bytes(sorted.join("\n").as_bytes());
    digest.hash[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A CI node as a round sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct CiNode {
    pub name: String,
    pub labels: HashMap<String, String>,
    pub prefetched: Option<String>,
    pub tainted: bool,
    pub schedulable: bool,
    pub joined: Option<DateTime<Utc>>,
}

impl CiNode {
    fn from_api(node: &Value, taint: &str) -> Option<Self> {
        let ready = node["status"]["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|c| c["type"] == "Ready" && c["status"] == "True");
        Some(Self {
            name: node["metadata"]["name"].as_str()?.to_string(),
            labels: node["metadata"]["labels"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
                .collect(),
            prefetched: node["metadata"]["annotations"][PREFETCHED]
                .as_str()
                .map(String::from),
            tainted: node["spec"]["taints"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|t| t["key"] == taint),
            schedulable: ready && !node["spec"]["unschedulable"].as_bool().unwrap_or(false),
            joined: node["metadata"]["creationTimestamp"]
                .as_str()
                .and_then(|t| t.parse().ok()),
        })
    }
}

/// A prefetch job as a round sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefetchJob {
    pub node: String,
    pub images: String,
    pub succeeded: bool,
}

impl PrefetchJob {
    fn from_api(job: &Value) -> Option<Self> {
        let labels = &job["metadata"]["labels"];
        Some(Self {
            node: labels[NODE_LABEL].as_str()?.to_string(),
            images: labels[IMAGES_LABEL].as_str()?.to_string(),
            succeeded: job["status"]["succeeded"].as_u64().unwrap_or(0) > 0,
        })
    }
}

/// How much a prefetch job takes onto its node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The image of one job, to open a new node with.
    First,
    /// Every image of the node.
    All,
}

/// A pod waiting for a node to run on.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitingPod {
    pub job: String,
    pub selector: HashMap<String, String>,
}

impl WaitingPod {
    /// `None` for a pod with a node, or that does not say its CI job.
    fn from_api(pod: &Value) -> Option<Self> {
        if pod["spec"]["nodeName"].is_string() || pod["status"]["phase"] != "Pending" {
            return None;
        }
        let annotations = &pod["metadata"]["annotations"];
        Some(Self {
            job: JOB_ANNOTATIONS
                .iter()
                .find_map(|key| annotations[*key].as_str())?
                .to_string(),
            selector: pod["spec"]["nodeSelector"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
                .collect(),
        })
    }
}

/// The job whose image a new node with `labels` takes first: of `jobs`, the
/// node's own in order, the one most of the `waiting` pods that may run there
/// are of, or else the first with an image.
pub fn first_job<'a>(
    jobs: &'a [String],
    image_of: &HashMap<String, String>,
    waiting: &[WaitingPod],
    labels: &HashMap<String, String>,
) -> Option<&'a String> {
    let pods_of = |job: &String| {
        waiting
            .iter()
            .filter(|pod| pod.job == *job)
            .filter(|pod| pod.selector.iter().all(|(k, v)| labels.get(k) == Some(v)))
            .count()
    };
    let served: Vec<&String> = jobs
        .iter()
        .filter(|job| image_of.contains_key(*job))
        .collect();
    served.iter().copied().rev().max_by_key(|job| pods_of(job))
}

/// What a round does.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Nodes that took `images` with a job that succeeded.
    pub record: Vec<String>,
    /// Nodes to lift the taint from, and whether only the grace ran out.
    pub lift: Vec<(String, bool)>,
    /// Nodes to launch a prefetch job on, and how much it takes.
    pub launch: Vec<(String, Stage)>,
}

/// The round for the image set `images`. A job that has not succeeded holds
/// its node until Kubernetes deletes it (`ttlSecondsAfterFinished`), so a
/// node whose prefetch keeps failing waits that long between attempts.
pub fn plan(
    nodes: &[CiNode],
    jobs: &[PrefetchJob],
    images: &str,
    max_jobs: usize,
    taint_grace: Duration,
    now: DateTime<Utc>,
) -> Plan {
    let succeeded: HashMap<&str, HashSet<&str>> =
        jobs.iter()
            .filter(|j| j.succeeded)
            .fold(HashMap::new(), |mut by_node, job| {
                by_node
                    .entry(job.node.as_str())
                    .or_default()
                    .insert(job.images.as_str());
                by_node
            });
    let busy: HashSet<&str> = jobs
        .iter()
        .filter(|j| !j.succeeded)
        .map(|j| j.node.as_str())
        .collect();
    let mut plan = Plan::default();
    let mut free = max_jobs.saturating_sub(busy.len());
    for node in nodes {
        let took = succeeded.get(node.name.as_str());
        let current = node.prefetched.as_deref() == Some(images)
            || took.is_some_and(|sets| sets.contains(images));
        if current && node.prefetched.as_deref() != Some(images) {
            plan.record.push(node.name.clone());
        }
        if node.tainted {
            let has_images = node.prefetched.is_some() || took.is_some();
            let overdue = node
                .joined
                .is_some_and(|joined| (now - joined).to_std().unwrap_or_default() >= taint_grace);
            if has_images || overdue {
                plan.lift.push((node.name.clone(), !has_images));
            }
        }
        if !current && node.schedulable && !busy.contains(node.name.as_str()) && free > 0 {
            let new = node.tainted && node.prefetched.is_none() && took.is_none();
            let stage = if new { Stage::First } else { Stage::All };
            plan.launch.push((node.name.clone(), stage));
            free -= 1;
        }
    }
    plan
}

/// A node's own jobs and the images that serve them.
pub type NodeWants = (Vec<String>, Vec<String>);

/// What [`group_nodes`] makes of the CI nodes.
pub struct Grouping {
    /// `(key, nodes)` by image set, the key empty for nodes whose jobs have
    /// no image.
    pub groups: Vec<(String, Vec<CiNode>)>,
    /// Each node's own jobs and images, by name.
    pub wanted: HashMap<String, NodeWants>,
    /// Each node's labels, by name.
    pub labels: HashMap<String, HashMap<String, String>>,
}

/// Nodes grouped by the image set they take, as `(key, nodes)` with an
/// empty key for nodes whose jobs have no image, and each node's own jobs
/// and images by name. Two nodes with different jobs can share a key, as
/// when a job limited to some nodes has no image yet: each launches with
/// its own jobs, so a node never prefetches a job its labels do not take.
pub fn group_nodes(
    config: &PrefetchConfig,
    nodes: Vec<CiNode>,
    image_of: &HashMap<String, String>,
) -> Grouping {
    let mut groups: Vec<(String, Vec<CiNode>)> = Vec::new();
    let mut wanted = HashMap::new();
    let mut labels = HashMap::new();
    for node in nodes {
        let node_jobs = config.jobs_for(&node.labels);
        let images: Vec<String> = node_jobs
            .iter()
            .filter_map(|job| image_of.get(job).cloned())
            .collect();
        let key = if images.is_empty() {
            String::new()
        } else {
            images_key(&images)
        };
        wanted.insert(node.name.clone(), (node_jobs, images));
        labels.insert(node.name.clone(), node.labels.clone());
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, members)) => members.push(node),
            None => groups.push((key, vec![node])),
        }
    }
    Grouping {
        groups,
        wanted,
        labels,
    }
}

/// The rounds of nodes grouped by the image set they take, as
/// `(key, nodes)` with an empty key for nodes whose jobs have no image:
/// they launch at most `max_jobs` prefetch jobs between them, counting those
/// still running.
pub fn plan_groups(
    groups: &[(String, Vec<CiNode>)],
    jobs: &[PrefetchJob],
    max_jobs: usize,
    taint_grace: Duration,
    now: DateTime<Utc>,
) -> Vec<(String, Plan)> {
    let running: HashSet<&str> = jobs
        .iter()
        .filter(|j| !j.succeeded)
        .map(|j| j.node.as_str())
        .collect();
    let mut free = max_jobs.saturating_sub(running.len());
    groups
        .iter()
        .map(|(key, nodes)| {
            let budget = if key.is_empty() { 0 } else { free };
            let plan = plan(nodes, jobs, key, running.len() + budget, taint_grace, now);
            free -= plan.launch.len().min(free);
            (key.clone(), plan)
        })
        .collect()
}

/// Launches prefetch jobs while this replica leads; a deposed leader exits,
/// so the loop never has to stop.
pub(crate) async fn run(
    config: PrefetchConfig,
    kube: Kube,
    role: Role,
    storage: BesStorage,
    leases: Arc<WarmLeases>,
) {
    role.led().await;
    info!(
        "prefetch jobs: the images of {} on the nodes {} (every {:?})",
        rbe_core::env::var("FERRIS_PREFETCH_JOBS").unwrap_or_default(),
        config.node_selector,
        config.interval
    );
    let mut interval = tokio::time::interval(config.interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let Err(e) = round(&config, &kube, &storage, &leases).await {
            warn!("prefetch jobs: {e:#}");
        }
    }
}

async fn get(kube: &Kube, path: &str) -> anyhow::Result<Value> {
    let (status, body) = kube.call(Method::GET, path, None).await?;
    anyhow::ensure!(status == StatusCode::OK, "GET {path}: {status} {body}");
    Ok(body)
}

/// `selector` percent-encoded for a `labelSelector` query parameter, set-based
/// ones (`workload in (ci-ephemeral,ci-protected)`) included.
fn selector(selector: &str) -> String {
    selector
        .replace('%', "%25")
        .replace('/', "%2F")
        .replace('=', "%3D")
        .replace(',', "%2C")
        .replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29")
        .replace('!', "%21")
}

async fn round(
    config: &PrefetchConfig,
    kube: &Kube,
    storage: &BesStorage,
    leases: &WarmLeases,
) -> anyhow::Result<()> {
    let profiles = leases.profiles(storage).await?;
    let repo = Some(config.repo.as_str()).filter(|r| !r.is_empty());
    let names = config.job_names();
    leases.report_job_images(&profiles, &names, repo);
    let image_of: HashMap<String, String> = names
        .iter()
        .filter_map(|job| {
            let image = leases.image_for(&profiles, job, repo, |_| true)?;
            Some((job.clone(), image.published.image))
        })
        .collect();
    let nodes_body = get(
        kube,
        &format!(
            "/api/v1/nodes?labelSelector={}",
            selector(&config.node_selector)
        ),
    )
    .await?;
    let nodes: Vec<CiNode> = nodes_body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| CiNode::from_api(n, &config.taint))
        .collect();
    let jobs_path = format!("/apis/batch/v1/namespaces/{}/jobs", config.namespace);
    let jobs_body = get(
        kube,
        &format!("{jobs_path}?labelSelector={COMPONENT_LABEL}%3D{COMPONENT}"),
    )
    .await?;
    let jobs: Vec<PrefetchJob> = jobs_body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(PrefetchJob::from_api)
        .collect();
    let Grouping {
        groups,
        wanted,
        labels,
    } = group_nodes(config, nodes, &image_of);
    let plans = plan_groups(
        &groups,
        &jobs,
        config.max_jobs,
        config.taint_grace,
        Utc::now(),
    );
    let opens_a_node = plans
        .iter()
        .flat_map(|(_, plan)| &plan.launch)
        .any(|(_, stage)| *stage == Stage::First);
    let waiting = if opens_a_node {
        waiting_pods(kube, &config.namespace).await
    } else {
        Vec::new()
    };
    let mut template = None;
    for (key, plan) in &plans {
        for node in &plan.record {
            patch_node(
                kube,
                node,
                json!({"metadata": {"annotations": {PREFETCHED: key}}}),
            )
            .await?;
            info!("prefetch jobs: {node} holds the images {key}");
        }
        for (node, overdue) in &plan.lift {
            lift_taint(kube, node, &config.taint).await?;
            if *overdue {
                warn!(
                    "prefetch jobs: {node} has no images after {:?}; lifted its {} taint anyway",
                    config.taint_grace, config.taint
                );
            } else {
                info!("prefetch jobs: {node} open to jobs");
            }
        }
        if plan.launch.is_empty() {
            continue;
        }
        if template.is_none() {
            template = Some(rbe_kube::read_job_template(&config.template)?);
        }
        let template = template.as_ref().expect("read above");
        for (node, stage) in &plan.launch {
            let (node_jobs, images) = &wanted[node];
            let first = match stage {
                Stage::First => first_job(node_jobs, &image_of, &waiting, &labels[node]),
                Stage::All => None,
            };
            let only;
            let (key, node_jobs, images) = match first {
                Some(job) => {
                    let image = image_of[job].clone();
                    only = (
                        images_key(std::slice::from_ref(&image)),
                        vec![job.clone()],
                        vec![image],
                    );
                    (&only.0, &only.1, &only.2)
                }
                None => (key, node_jobs, images),
            };
            let (status, body) = kube
                .call(
                    Method::POST,
                    &jobs_path,
                    Some((
                        "application/json",
                        config.job_for(template, node, key, node_jobs),
                    )),
                )
                .await?;
            anyhow::ensure!(
                status.is_success(),
                "creating the prefetch job of {node}: {status} {body}"
            );
            info!(
                "prefetch jobs: launched {} for {node}: {} ({key})",
                body["metadata"]["name"].as_str().unwrap_or("?"),
                images.join(", ")
            );
        }
    }
    Ok(())
}

/// The pods of `namespace` waiting for a node. Listing them only chooses what
/// comes first, so a failure leaves the usual order.
async fn waiting_pods(kube: &Kube, namespace: &str) -> Vec<WaitingPod> {
    let path = format!("/api/v1/namespaces/{namespace}/pods?fieldSelector=status.phase%3DPending");
    match get(kube, &path).await {
        Ok(body) => body["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(WaitingPod::from_api)
            .collect(),
        Err(e) => {
            warn!("prefetch jobs: listing the waiting pods: {e:#}");
            Vec::new()
        }
    }
}

async fn patch_node(kube: &Kube, node: &str, patch: Value) -> anyhow::Result<()> {
    let path = format!("/api/v1/nodes/{node}");
    let (status, body) = kube
        .call(
            Method::PATCH,
            &path,
            Some(("application/merge-patch+json", patch)),
        )
        .await?;
    anyhow::ensure!(status.is_success(), "PATCH {path}: {status} {body}");
    Ok(())
}

/// Removes `taint` from `node`. The resource version makes a patch over a
/// taint list changed meanwhile fail instead of dropping that change.
async fn lift_taint(kube: &Kube, node: &str, taint: &str) -> anyhow::Result<()> {
    let current = get(kube, &format!("/api/v1/nodes/{node}")).await?;
    let taints: Vec<Value> = current["spec"]["taints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["key"] != taint)
        .cloned()
        .collect();
    patch_node(
        kube,
        node,
        json!({
            "metadata": {"resourceVersion": current["metadata"]["resourceVersion"]},
            "spec": {"taints": taints},
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equality_and_set_based_selectors_are_encoded_for_the_query() {
        assert_eq!(selector("workload=ci-ephemeral"), "workload%3Dci-ephemeral");
        assert_eq!(
            selector("workload in (ci-ephemeral,ci-protected)"),
            "workload%20in%20%28ci-ephemeral%2Cci-protected%29"
        );
        assert_eq!(
            selector("kubernetes.io/arch=arm64,!spot"),
            "kubernetes.io%2Farch%3Darm64%2C%21spot"
        );
    }

    const GRACE: Duration = Duration::from_secs(900);

    fn now() -> DateTime<Utc> {
        "2026-11-05T12:00:00Z".parse().unwrap()
    }

    fn node(name: &str, prefetched: Option<&str>, tainted: bool) -> CiNode {
        CiNode {
            name: name.into(),
            labels: HashMap::new(),
            prefetched: prefetched.map(String::from),
            tainted,
            schedulable: true,
            joined: Some(now() - chrono::Duration::minutes(5)),
        }
    }

    fn job(node: &str, images: &str, succeeded: bool) -> PrefetchJob {
        PrefetchJob {
            node: node.into(),
            images: images.into(),
            succeeded,
        }
    }

    #[test]
    fn a_node_without_the_current_images_gets_a_job_and_one_with_them_none() {
        let nodes = [node("a", Some("old"), false), node("b", Some("new"), false)];
        let plan = plan(&nodes, &[], "new", 4, GRACE, now());
        assert_eq!(plan.launch, vec![("a".to_string(), Stage::All)]);
        assert!(plan.record.is_empty() && plan.lift.is_empty());
    }

    #[test]
    fn a_succeeded_job_is_recorded_and_opens_its_tainted_node() {
        let nodes = [node("a", None, true)];
        let plan = plan(&nodes, &[job("a", "new", true)], "new", 4, GRACE, now());
        assert_eq!(plan.record, vec!["a".to_string()]);
        assert_eq!(plan.lift, vec![("a".to_string(), false)]);
        assert!(plan.launch.is_empty());
    }

    #[test]
    fn a_node_with_older_images_is_opened_and_refreshed() {
        let nodes = [node("a", None, true)];
        let plan = plan(&nodes, &[job("a", "old", true)], "new", 4, GRACE, now());
        assert!(plan.record.is_empty());
        assert_eq!(plan.lift, vec![("a".to_string(), false)]);
        assert_eq!(plan.launch, vec![("a".to_string(), Stage::All)]);
    }

    #[test]
    fn a_job_that_has_not_succeeded_holds_its_node_and_a_slot() {
        let nodes = [
            node("a", None, true),
            node("b", None, false),
            node("c", None, false),
        ];
        let jobs = [job("a", "new", false)];
        let plan = plan(&nodes, &jobs, "new", 2, GRACE, now());
        assert_eq!(plan.launch, vec![("b".to_string(), Stage::All)]);
        assert!(plan.lift.is_empty());
    }

    #[test]
    fn a_new_node_opens_with_one_image_and_then_takes_the_rest() {
        let new = node("a", None, true);
        let round = |jobs: &[PrefetchJob], node: &CiNode| {
            plan(std::slice::from_ref(node), jobs, "all", 4, GRACE, now())
        };
        let stage = |stage| vec![("a".to_string(), stage)];
        assert_eq!(round(&[], &new).launch, stage(Stage::First));
        let running = round(&[job("a", "first", false)], &new);
        assert!(running.launch.is_empty() && running.lift.is_empty());
        let done = round(&[job("a", "first", true)], &new);
        assert_eq!(done.lift, vec![("a".to_string(), false)]);
        assert!(done.record.is_empty(), "it does not hold them all yet");
        assert_eq!(done.launch, stage(Stage::All));
        let open = node("a", None, false);
        let both = [job("a", "first", true), job("a", "all", false)];
        assert!(round(&both, &open).launch.is_empty());
        let both = [job("a", "first", true), job("a", "all", true)];
        assert_eq!(round(&both, &open).record, vec!["a".to_string()]);
    }

    #[test]
    fn a_new_leader_takes_up_an_open_node_where_it_was() {
        let open = node("a", None, false);
        let plan = plan(&[open], &[], "all", 4, GRACE, now());
        assert_eq!(plan.launch, vec![("a".to_string(), Stage::All)]);
    }

    fn waiting(job: &str, workload: &str) -> WaitingPod {
        WaitingPod {
            job: job.into(),
            selector: labels(&[("workload", workload)]),
        }
    }

    #[test]
    fn a_new_node_takes_first_the_image_most_pods_waiting_for_it_need() {
        let jobs: Vec<String> = ["build", "test", "lint", "gone"].map(String::from).into();
        let image_of: HashMap<String, String> = ["build", "test", "lint"]
            .map(|job| (job.to_string(), format!("warm/{job}/1")))
            .into();
        let mine = labels(&[("workload", "ci-ephemeral"), ("arch", "arm64")]);
        let first = |pods: &[WaitingPod]| first_job(&jobs, &image_of, pods, &mine).cloned();
        assert_eq!(
            first(&[]).as_deref(),
            Some("build"),
            "no pods: the usual order"
        );
        let mr = "ci-ephemeral";
        assert_eq!(first(&[waiting("test", mr)]).as_deref(), Some("test"));
        assert_eq!(
            first(&[
                waiting("test", mr),
                waiting("lint", mr),
                waiting("lint", mr)
            ])
            .as_deref(),
            Some("lint")
        );
        assert_eq!(
            first(&[waiting("lint", mr), waiting("test", mr)]).as_deref(),
            Some("test"),
            "a tie: the first in order"
        );
        assert_eq!(
            first(&[waiting("lint", "ci-protected")]).as_deref(),
            Some("build"),
            "a pod that cannot run there"
        );
        assert_eq!(
            first(&[waiting("gone", mr), waiting("other", mr)]).as_deref(),
            Some("build"),
            "jobs no image serves, or not of the node"
        );
        assert_eq!(first_job(&jobs, &HashMap::new(), &[], &mine), None);
    }

    #[test]
    fn a_waiting_pod_says_its_job_by_either_annotation() {
        let pod = |annotations: Value, node: Value, phase: &str| {
            WaitingPod::from_api(&json!({
                "metadata": {"annotations": annotations},
                "spec": {"nodeName": node, "nodeSelector": {"workload": "ci-ephemeral"}},
                "status": {"phase": phase}
            }))
        };
        let gitlab =
            json!({"job.runner.gitlab.com/name": "quality:test", "job.runner.gitlab.com/id": "1"});
        assert_eq!(
            pod(gitlab.clone(), Value::Null, "Pending"),
            Some(waiting("quality:test", "ci-ephemeral"))
        );
        assert_eq!(
            pod(json!({"ferrisrbe.dev/job": "lint"}), Value::Null, "Pending"),
            Some(waiting("lint", "ci-ephemeral"))
        );
        assert_eq!(pod(json!({}), Value::Null, "Pending"), None);
        assert_eq!(pod(Value::Null, Value::Null, "Pending"), None);
        assert_eq!(
            pod(gitlab.clone(), json!("ip-1"), "Pending"),
            None,
            "it has a node"
        );
        assert_eq!(pod(gitlab, Value::Null, "Running"), None);
    }

    #[test]
    fn a_node_tainted_past_the_grace_is_opened_without_images() {
        let mut late = node("a", None, true);
        late.joined = Some(now() - chrono::Duration::minutes(20));
        let plan = plan(&[late], &[job("a", "new", false)], "new", 4, GRACE, now());
        assert_eq!(plan.lift, vec![("a".to_string(), true)]);
    }

    #[test]
    fn an_unschedulable_node_gets_no_job() {
        let mut cordoned = node("a", None, false);
        cordoned.schedulable = false;
        assert!(plan(&[cordoned], &[], "new", 4, GRACE, now())
            .launch
            .is_empty());
    }

    #[test]
    fn no_images_launch_nothing() {
        let plan = plan(&[node("a", None, false)], &[], "", 0, GRACE, now());
        assert!(plan.launch.is_empty());
    }

    #[test]
    fn the_images_key_ignores_order_and_repeats() {
        let a = images_key(&["warm/x/1".into(), "warm/y/2".into()]);
        let b = images_key(&["warm/y/2".into(), "warm/x/1".into(), "warm/x/1".into()]);
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert_ne!(a, images_key(&["warm/x/2".into(), "warm/y/2".into()]));
    }

    #[test]
    fn a_job_is_pinned_to_its_node_with_the_jobs_as_arguments() {
        let config = PrefetchConfig {
            namespace: "gitlab".into(),
            template: PathBuf::new(),
            jobs: vec![
                PrefetchEntry::parse("quality:build").unwrap(),
                PrefetchEntry::parse("quality:test").unwrap(),
            ],
            repo: "https://git/acme".into(),
            node_selector: String::new(),
            taint: "ferris-generation".into(),
            taint_grace: GRACE,
            max_jobs: 4,
            interval: Duration::from_secs(30),
        };
        let template = json!({
            "metadata": {"labels": {"app": "rbe-prefetch"}},
            "spec": {"template": {"spec": {"containers": [{
                "name": "prefetch",
                "env": [{"name": "CI_PROJECT_URL", "value": "stale"}]
            }]}}}
        });
        let job = config.job_for(
            &template,
            "ip-1.ec2.internal",
            "abcd",
            &["quality:build".into(), "quality:test".into()],
        );
        assert_eq!(job["metadata"]["generateName"], "rbe-prefetch-");
        assert_eq!(job["metadata"]["labels"]["app"], "rbe-prefetch");
        assert_eq!(job["metadata"]["labels"][NODE_LABEL], "ip-1.ec2.internal");
        let pod = &job["spec"]["template"];
        assert_eq!(pod["metadata"]["labels"][IMAGES_LABEL], "abcd");
        assert_eq!(pod["spec"]["nodeName"], "ip-1.ec2.internal");
        let container = &pod["spec"]["containers"][0];
        assert_eq!(container["args"], json!(["quality:build", "quality:test"]));
        assert_eq!(
            container["env"],
            json!([
                {"name": "REPO_URL", "value": "https://git/acme"},
                {"name": "CI_PROJECT_URL", "value": "https://git/acme"}
            ])
        );
    }

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn an_entry_names_a_job_and_optionally_the_node_labels_it_is_limited_to() {
        assert_eq!(
            PrefetchEntry::parse("quality:build"),
            Some(PrefetchEntry {
                job: "quality:build".into(),
                on: vec![]
            })
        );
        assert_eq!(
            PrefetchEntry::parse("deploy@workload=ci-protected,kubernetes.io/arch=arm64"),
            Some(PrefetchEntry {
                job: "deploy".into(),
                on: vec![
                    ("workload".into(), "ci-protected".into()),
                    ("kubernetes.io/arch".into(), "arm64".into())
                ]
            })
        );
        for bad in ["", "@workload=x", "deploy@workload", "deploy@=x", "deploy@"] {
            assert_eq!(PrefetchEntry::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_node_takes_the_jobs_of_every_entry_its_labels_meet() {
        let config = PrefetchConfig {
            namespace: String::new(),
            template: PathBuf::new(),
            jobs: [
                "quality:build",
                "quality:test",
                "deploy@workload=ci-protected",
            ]
            .iter()
            .map(|e| PrefetchEntry::parse(e).unwrap())
            .collect(),
            repo: String::new(),
            node_selector: String::new(),
            taint: String::new(),
            taint_grace: GRACE,
            max_jobs: 4,
            interval: Duration::from_secs(30),
        };
        assert_eq!(
            config.jobs_for(&labels(&[("workload", "ci-ephemeral")])),
            vec!["quality:build".to_string(), "quality:test".to_string()]
        );
        assert_eq!(
            config.jobs_for(&labels(&[("workload", "ci-protected")])),
            vec![
                "quality:build".to_string(),
                "quality:test".to_string(),
                "deploy".to_string()
            ]
        );
        assert_eq!(
            config.job_names(),
            vec![
                "quality:build".to_string(),
                "quality:test".to_string(),
                "deploy".to_string()
            ]
        );
    }

    #[test]
    fn groups_of_nodes_share_the_cap_on_running_jobs() {
        let groups = vec![
            (
                "mr".to_string(),
                vec![node("e1", None, true), node("e2", None, true)],
            ),
            ("protected".to_string(), vec![node("p1", None, true)]),
        ];
        let running = [job("e0", "mr", false)];
        let plans = plan_groups(&groups, &running, 2, GRACE, now());
        let launched: Vec<&str> = plans
            .iter()
            .flat_map(|(_, p)| &p.launch)
            .map(|(node, _)| node.as_str())
            .collect();
        assert_eq!(launched, vec!["e1"], "one slot left after the running job");

        let plans = plan_groups(&groups, &[], 3, GRACE, now());
        let first = |name: &str| (name.to_string(), Stage::First);
        assert_eq!(plans[0].1.launch, vec![first("e1"), first("e2")]);
        assert_eq!(plans[1].1.launch, vec![first("p1")]);
    }

    #[test]
    fn nodes_whose_jobs_have_no_image_launch_nothing_but_open_after_the_grace() {
        let mut late = node("x", None, true);
        late.joined = Some(now() - chrono::Duration::minutes(20));
        let plans = plan_groups(&[(String::new(), vec![late])], &[], 4, GRACE, now());
        assert!(plans[0].1.launch.is_empty());
        assert_eq!(plans[0].1.lift, vec![("x".to_string(), true)]);
    }

    #[test]
    fn a_node_launches_with_its_own_jobs_even_when_it_shares_a_key() {
        let config = PrefetchConfig {
            namespace: String::new(),
            template: PathBuf::new(),
            jobs: ["quality:build", "deploy@workload=ci-protected"]
                .iter()
                .map(|e| PrefetchEntry::parse(e).unwrap())
                .collect(),
            repo: String::new(),
            node_selector: String::new(),
            taint: String::new(),
            taint_grace: GRACE,
            max_jobs: 4,
            interval: Duration::from_secs(30),
        };
        let mut protected = node("p1", None, true);
        protected.labels = labels(&[("workload", "ci-protected")]);
        let mut ephemeral = node("e1", None, true);
        ephemeral.labels = labels(&[("workload", "ci-ephemeral")]);
        let image_of = HashMap::from([("quality:build".to_string(), "warm/b/1".to_string())]);

        let Grouping {
            groups,
            wanted,
            labels,
        } = group_nodes(&config, vec![protected, ephemeral], &image_of);

        assert_eq!(groups.len(), 1, "deploy has no image yet: one image set");
        assert_eq!(
            wanted["p1"].0,
            vec!["quality:build".to_string(), "deploy".to_string()]
        );
        assert_eq!(wanted["e1"].0, vec!["quality:build".to_string()]);
        assert_eq!(wanted["e1"].1, vec!["warm/b/1".to_string()]);
        assert_eq!(labels["p1"]["workload"], "ci-protected");
    }
}
