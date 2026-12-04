//! Node group of the worker Deployment, enabled by `FERRIS_AUTOSCALE_NODEGROUP`
//! and `FERRIS_AUTOSCALE_EKS_CLUSTER` next to `FERRIS_AUTOSCALE_DEPLOYMENT`, and
//! node group of the producer jobs, enabled by `FERRIS_SNAPSHOT_NODEGROUP` next
//! to `FERRIS_SNAPSHOT_JOB_TEMPLATE`: the same sizing, with the pods of the jobs
//! that have not finished as the demand instead of the Deployment's replicas.
//!
//! The leader keeps `ceil(replicas / FERRIS_AUTOSCALE_WORKERS_PER_NODE)` nodes in
//! the EKS managed node group. Sizes come from the group's Auto Scaling group:
//! after a termination the EKS `desiredSize` keeps the old value for minutes,
//! and a worker asking for a node in that window waited for it. The group grows
//! with `SetDesiredCapacity` as soon as the Deployment wants more workers than
//! it holds, or with `UpdateNodegroupConfig` when that exceeds its maximum. It
//! never lowers the desired size, since AWS would then choose the instance to
//! remove and could take a busy one: once the group has more nodes than the
//! workers need, it cordons a node that runs no worker pod, checks it is still
//! empty, and terminates exactly that instance with
//! `TerminateInstanceInAutoScalingGroup`, which decrements the desired
//! capacity. A node whose instance the group no longer runs, such as one
//! AZRebalance or a spot interruption took, is left out and its worker pods
//! wait for a node; counting it made the group terminate the new node it had
//! just launched, again and again. A node younger than `MIN_NODE_AGE` is
//! never removed. A group EKS calls `DEGRADED` only because the Auto Scaling
//! group could not launch instances, as when spot has no capacity, is sized
//! like an `ACTIVE` one.
//!
//! AWS calls are signed with the credentials `object_store` resolves from the
//! standard `AWS_*` environment, IRSA included.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tracing::{error, info, warn};

use super::autoscale::{AutoscaleConfig, Fleet, KubeFleet};
use super::aws::Aws;
use super::snapshot::{SnapshotConfig, JOB_POD_SELECTOR};
use rbe_core::role::Role;
use rbe_kube::Kube;
use rbe_metrics::Metrics;

/// EKS throttles its control-plane API, and an instance takes minutes to boot.
const INTERVAL: Duration = Duration::from_secs(10);
/// A terminated node stays listed until the cloud controller deletes it.
const FORGET_TERMINATED: Duration = Duration::from_secs(30 * 60);
/// A node younger than this may still be waiting for the worker it was launched for.
const MIN_NODE_AGE: Duration = Duration::from_secs(3 * 60);

/// Node group settings, from the environment.
#[derive(Debug, Clone)]
pub struct NodegroupConfig {
    pub cluster: String,
    pub nodegroup: String,
    pub workers_per_node: usize,
    pub namespace: String,
    pub pod_selector: String,
}

impl NodegroupConfig {
    /// `None` unless `FERRIS_AUTOSCALE_NODEGROUP` names the workers' node group.
    pub fn from_env(workers: &AutoscaleConfig) -> anyhow::Result<Option<Self>> {
        let var = rbe_core::env::non_empty;
        let Some(nodegroup) = var("FERRIS_AUTOSCALE_NODEGROUP") else {
            return Ok(None);
        };
        let cluster = var("FERRIS_AUTOSCALE_EKS_CLUSTER").ok_or_else(|| {
            anyhow::anyhow!("FERRIS_AUTOSCALE_NODEGROUP needs FERRIS_AUTOSCALE_EKS_CLUSTER")
        })?;
        let workers_per_node = match var("FERRIS_AUTOSCALE_WORKERS_PER_NODE") {
            Some(value) => value.parse::<usize>()?.max(1),
            None => 1,
        };
        Ok(Some(Self {
            cluster,
            nodegroup,
            workers_per_node,
            namespace: workers.namespace.clone(),
            pod_selector: var("FERRIS_AUTOSCALE_POD_SELECTOR")
                .unwrap_or_else(|| format!("app={}", workers.deployment)),
        }))
    }

    /// The producer jobs' node group: `None` unless `FERRIS_SNAPSHOT_NODEGROUP`
    /// names it. It shares `FERRIS_AUTOSCALE_EKS_CLUSTER`, and
    /// `FERRIS_SNAPSHOT_JOBS_PER_NODE` (1) jobs fit a node.
    pub fn for_jobs(jobs: &SnapshotConfig) -> anyhow::Result<Option<Self>> {
        let var = rbe_core::env::non_empty;
        let Some(nodegroup) = var("FERRIS_SNAPSHOT_NODEGROUP") else {
            return Ok(None);
        };
        let cluster = var("FERRIS_AUTOSCALE_EKS_CLUSTER").ok_or_else(|| {
            anyhow::anyhow!("FERRIS_SNAPSHOT_NODEGROUP needs FERRIS_AUTOSCALE_EKS_CLUSTER")
        })?;
        let workers_per_node = match var("FERRIS_SNAPSHOT_JOBS_PER_NODE") {
            Some(value) => value.parse::<usize>()?.max(1),
            None => 1,
        };
        Ok(Some(Self {
            cluster,
            nodegroup,
            workers_per_node,
            namespace: jobs.namespace.clone(),
            pod_selector: JOB_POD_SELECTOR.to_string(),
        }))
    }

    pub fn needed(&self, replicas: usize) -> usize {
        replicas.div_ceil(self.workers_per_node)
    }
}

/// The node group's scaling state, sizes from its Auto Scaling group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nodegroup {
    pub desired: usize,
    pub max: usize,
    /// [`accepts_changes`] of the group.
    pub active: bool,
    pub asg: String,
    /// Instances the group runs or is starting.
    pub instances: HashSet<String>,
}

impl Nodegroup {
    fn runs(&self, node: &Node) -> bool {
        node.instance
            .as_ref()
            .is_none_or(|instance| self.instances.contains(instance))
    }
}

/// A node of the group, with the worker pods bound to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub instance: Option<String>,
    pub cordoned: bool,
    pub workers: usize,
    pub age: Duration,
}

/// One step of the node autoscaler.
#[derive(Debug, PartialEq, Eq)]
pub enum NodeStep {
    Hold,
    Grow { desired: usize, max: usize },
    Uncordon(String),
    Remove { node: String, instance: String },
}

/// What to do for `needed` nodes, given the group, its nodes and the worker
/// pods no node holds yet.
pub fn node_step(needed: usize, group: &Nodegroup, nodes: &[Node], unscheduled: usize) -> NodeStep {
    if !group.active {
        return NodeStep::Hold;
    }
    let (nodes, gone): (Vec<&Node>, Vec<&Node>) = nodes.iter().partition(|n| group.runs(n));
    let unscheduled = unscheduled + gone.iter().map(|n| n.workers).sum::<usize>();
    if needed > group.desired {
        return NodeStep::Grow {
            desired: needed,
            max: group.max.max(needed),
        };
    }
    if needed > nodes.iter().filter(|n| !n.cordoned).count() {
        return nodes
            .iter()
            .find(|n| n.cordoned)
            .map_or(NodeStep::Hold, |n| NodeStep::Uncordon(n.name.clone()));
    }
    if nodes.len() <= needed || unscheduled > 0 {
        return NodeStep::Hold;
    }
    nodes
        .iter()
        .filter(|n| n.workers == 0 && n.age >= MIN_NODE_AGE)
        .filter_map(|n| n.instance.as_ref().map(|instance| (n, instance)))
        .max_by_key(|(n, _)| n.cordoned)
        .map_or(NodeStep::Hold, |(n, instance)| NodeStep::Remove {
            node: n.name.clone(),
            instance: instance.clone(),
        })
}

/// The workers' node group and its nodes.
pub(crate) trait NodePool {
    async fn replicas(&self) -> anyhow::Result<usize>;
    async fn nodegroup(&self) -> anyhow::Result<Nodegroup>;
    /// The group's nodes and the number of worker pods bound to none.
    async fn nodes(&self) -> anyhow::Result<(Vec<Node>, usize)>;
    async fn grow(&self, group: &Nodegroup, desired: usize, max: usize) -> anyhow::Result<()>;
    async fn cordon(&self, node: &str, cordoned: bool) -> anyhow::Result<()>;
    /// Terminates the instance and decrements the group's desired size.
    async fn terminate(&self, instance: &str) -> anyhow::Result<()>;
}

/// The node group through the Kubernetes, EKS and Auto Scaling APIs. Its
/// demand is the replicas of `fleet`, or without one the pods of
/// `pod_selector` that have not finished.
pub struct KubeNodePool {
    config: NodegroupConfig,
    fleet: Option<KubeFleet>,
    kube: Kube,
    aws: Aws,
}

impl KubeNodePool {
    pub fn new(config: NodegroupConfig, workers: Option<&AutoscaleConfig>) -> anyhow::Result<Self> {
        Ok(Self {
            config,
            fleet: workers.map(KubeFleet::new).transpose()?,
            kube: Kube::in_cluster()?,
            aws: Aws::from_env()?,
        })
    }

    /// The pods of the selector that have not finished, bound or not.
    async fn live_pods(&self) -> anyhow::Result<Vec<Value>> {
        let pods = self
            .get(&format!(
                "/api/v1/namespaces/{}/pods?labelSelector={}",
                self.config.namespace,
                label_selector(&self.config.pod_selector)
            ))
            .await?;
        Ok(pods["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|pod| {
                !matches!(
                    pod["status"]["phase"].as_str(),
                    Some("Succeeded" | "Failed")
                )
            })
            .cloned()
            .collect())
    }

    async fn get(&self, path: &str) -> anyhow::Result<Value> {
        let (status, body) = self.kube.call(Method::GET, path, None).await?;
        anyhow::ensure!(status == StatusCode::OK, "GET {path}: {status} {body}");
        Ok(body)
    }

    fn nodegroup_url(&self) -> String {
        format!(
            "https://eks.{}.amazonaws.com/clusters/{}/node-groups/{}",
            self.aws.region, self.config.cluster, self.config.nodegroup
        )
    }
}

fn label_selector(selector: &str) -> String {
    selector
        .replace('/', "%2F")
        .replace('=', "%3D")
        .replace(',', "%2C")
}

impl NodePool for KubeNodePool {
    async fn replicas(&self) -> anyhow::Result<usize> {
        match &self.fleet {
            Some(fleet) => fleet.replicas().await,
            None => Ok(self.live_pods().await?.len()),
        }
    }

    async fn nodegroup(&self) -> anyhow::Result<Nodegroup> {
        let (status, body) = self
            .aws
            .call("eks", Method::GET, self.nodegroup_url(), None)
            .await?;
        anyhow::ensure!(
            status == StatusCode::OK,
            "DescribeNodegroup: {status} {body}"
        );
        let group: Value = serde_json::from_str(&body)?;
        let asg = group["nodegroup"]["resources"]["autoScalingGroups"][0]["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("node group without an Auto Scaling group: {body}"))?
            .to_string();
        let body = self
            .autoscaling(format!(
                "Action=DescribeAutoScalingGroups&Version=2011-01-01\
                 &AutoScalingGroupNames.member.1={asg}"
            ))
            .await?;
        let instances = xml_running_instances(&body);
        let (Some(desired), Some(max)) = (
            xml_number(&body, "DesiredCapacity"),
            xml_number(&body, "MaxSize"),
        ) else {
            anyhow::bail!("DescribeAutoScalingGroups {asg}: {body}");
        };
        Ok(Nodegroup {
            desired,
            max,
            active: accepts_changes(&group["nodegroup"]),
            asg,
            instances,
        })
    }

    async fn nodes(&self) -> anyhow::Result<(Vec<Node>, usize)> {
        let nodes = self
            .get(&format!(
                "/api/v1/nodes?labelSelector={}",
                label_selector(&format!(
                    "eks.amazonaws.com/nodegroup={}",
                    self.config.nodegroup
                ))
            ))
            .await?;
        let pods = self.live_pods().await?;
        let mut workers: HashMap<&str, usize> = HashMap::new();
        let mut unscheduled = 0;
        for pod in &pods {
            match pod["spec"]["nodeName"].as_str() {
                Some(node) => *workers.entry(node).or_default() += 1,
                None => unscheduled += 1,
            }
        }
        let nodes = nodes["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|node| {
                let name = node["metadata"]["name"].as_str()?;
                Some(Node {
                    name: name.to_string(),
                    instance: node["spec"]["providerID"]
                        .as_str()
                        .and_then(|id| id.rsplit('/').next())
                        .filter(|id| id.starts_with("i-"))
                        .map(str::to_string),
                    cordoned: node["spec"]["unschedulable"].as_bool().unwrap_or(false),
                    workers: workers.get(name).copied().unwrap_or(0),
                    age: node["metadata"]["creationTimestamp"]
                        .as_str()
                        .and_then(|created| DateTime::parse_from_rfc3339(created).ok())
                        .map_or(Duration::MAX, |created| {
                            (Utc::now() - created.with_timezone(&Utc))
                                .to_std()
                                .unwrap_or_default()
                        }),
                })
            })
            .collect();
        Ok((nodes, unscheduled))
    }

    async fn grow(&self, group: &Nodegroup, desired: usize, max: usize) -> anyhow::Result<()> {
        if max <= group.max {
            self.autoscaling(format!(
                "Action=SetDesiredCapacity&Version=2011-01-01\
                 &AutoScalingGroupName={}&DesiredCapacity={desired}",
                group.asg
            ))
            .await?;
            return Ok(());
        }
        let body = json!({"scalingConfig": {"desiredSize": desired, "maxSize": max}});
        let (status, body) = self
            .aws
            .call(
                "eks",
                Method::POST,
                format!("{}/update-config", self.nodegroup_url()),
                Some(("application/json", body.to_string())),
            )
            .await?;
        anyhow::ensure!(
            status.is_success(),
            "UpdateNodegroupConfig: {status} {body}"
        );
        Ok(())
    }

    async fn cordon(&self, node: &str, cordoned: bool) -> anyhow::Result<()> {
        let path = format!("/api/v1/nodes/{node}");
        let (status, body) = self
            .kube
            .call(
                Method::PATCH,
                &path,
                Some((
                    "application/merge-patch+json",
                    json!({"spec": {"unschedulable": cordoned}}),
                )),
            )
            .await?;
        anyhow::ensure!(status.is_success(), "PATCH {path}: {status} {body}");
        Ok(())
    }

    async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
        self.autoscaling(format!(
            "Action=TerminateInstanceInAutoScalingGroup&Version=2011-01-01\
             &InstanceId={instance}&ShouldDecrementDesiredCapacity=true"
        ))
        .await?;
        Ok(())
    }
}

impl KubeNodePool {
    async fn autoscaling(&self, form: String) -> anyhow::Result<String> {
        self.aws.query("autoscaling", form).await
    }
}

/// Whether the EKS node group `nodegroup` can be sized: it is `ACTIVE`, or
/// `DEGRADED` by failed instance launches and nothing else.
fn accepts_changes(nodegroup: &Value) -> bool {
    match nodegroup["status"].as_str() {
        Some("ACTIVE") => true,
        Some("DEGRADED") => nodegroup["health"]["issues"]
            .as_array()
            .is_some_and(|issues| {
                !issues.is_empty()
                    && issues
                        .iter()
                        .all(|issue| issue["code"] == "AsgInstanceLaunchFailures")
            }),
        _ => false,
    }
}

/// The first `<tag>` of an Auto Scaling XML response as a number.
fn xml_number(body: &str, tag: &str) -> Option<usize> {
    xml_text(body, tag)?.parse().ok()
}

/// The instances of an Auto Scaling XML response that are in service or starting.
///
/// Each `<member>` of `<Instances>` is read whole: AWS puts `LifecycleState`
/// before `InstanceId`, and the order of the fields is not part of the API.
fn xml_running_instances(body: &str) -> HashSet<String> {
    let Some(start) = body.find("<Instances>") else {
        return HashSet::new();
    };
    let end = body[start..]
        .find("</Instances>")
        .map_or(body.len(), |end| start + end);
    body[start..end]
        .split("</member>")
        .filter_map(|member| {
            let instance = xml_text(member, "InstanceId")?;
            let state = xml_text(member, "LifecycleState")?;
            (state == "InService" || state.starts_with("Pending")).then(|| instance.to_string())
        })
        .collect()
}

/// The text of the first `<tag>` in `body`.
fn xml_text<'a>(body: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let start = body.find(&open)? + open.len();
    let end = start + body[start..].find('<')?;
    Some(body[start..end].trim())
}

/// Starts the node autoscaler when the environment enables it.
pub(crate) fn spawn_from_env(workers: &AutoscaleConfig, role: Role, metrics: Arc<Metrics>) {
    let config = match NodegroupConfig::from_env(workers) {
        Ok(Some(config)) => config,
        Ok(None) => return,
        Err(e) => return error!("node autoscaler disabled: {e:#}"),
    };
    match KubeNodePool::new(config.clone(), Some(workers)) {
        Ok(pool) => {
            tokio::spawn(run(config, pool, role, metrics));
        }
        Err(e) => error!("node autoscaler disabled: {e:#}"),
    }
}

/// Starts the producer jobs' node autoscaler when the environment enables it.
pub(crate) fn spawn_for_jobs(jobs: &SnapshotConfig, role: Role, metrics: Arc<Metrics>) {
    let config = match NodegroupConfig::for_jobs(jobs) {
        Ok(Some(config)) => config,
        Ok(None) => return,
        Err(e) => return error!("producer node autoscaler disabled: {e:#}"),
    };
    match KubeNodePool::new(config.clone(), None) {
        Ok(pool) => {
            tokio::spawn(run(config, pool, role, metrics));
        }
        Err(e) => error!("producer node autoscaler disabled: {e:#}"),
    }
}

/// Sizes the node group while this replica leads.
pub(crate) async fn run<P: NodePool>(
    config: NodegroupConfig,
    pool: P,
    role: Role,
    metrics: Arc<Metrics>,
) {
    role.led().await;
    info!(
        "node autoscaler sizing node group {}/{}: {} workers per node",
        config.cluster, config.nodegroup, config.workers_per_node
    );
    let mut terminated = HashMap::new();
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        terminated.retain(|_, at: &mut Instant| at.elapsed() < FORGET_TERMINATED);
        if let Err(e) = tick(&config, &pool, &mut terminated, &metrics).await {
            warn!("node autoscaler: {e:#}");
        }
    }
}

async fn tick<P: NodePool>(
    config: &NodegroupConfig,
    pool: &P,
    terminated: &mut HashMap<String, Instant>,
    metrics: &Metrics,
) -> anyhow::Result<()> {
    let replicas = pool.replicas().await?;
    let group = pool.nodegroup().await?;
    let live = |nodes: Vec<Node>| -> Vec<Node> {
        nodes
            .into_iter()
            .filter(|n| {
                n.instance
                    .as_ref()
                    .is_none_or(|i| !terminated.contains_key(i))
            })
            .collect()
    };
    let (nodes, unscheduled) = pool.nodes().await?;
    let nodes = live(nodes);
    metrics.set_node_group_nodes(&config.nodegroup, nodes.len());
    let needed = config.needed(replicas);
    match node_step(needed, &group, &nodes, unscheduled) {
        NodeStep::Hold => Ok(()),
        NodeStep::Grow { desired, max } => {
            info!(
                "node autoscaler: node group {} -> {desired} nodes for {replicas} workers",
                group.desired
            );
            pool.grow(&group, desired, max).await
        }
        NodeStep::Uncordon(node) => {
            info!("node autoscaler: uncordoning {node}, {needed} nodes needed");
            pool.cordon(&node, false).await
        }
        NodeStep::Remove { node, instance } => {
            pool.cordon(&node, true).await?;
            let (after, _) = pool.nodes().await?;
            if after.iter().any(|n| n.name == node && n.workers > 0) {
                info!("node autoscaler: {node} got a worker while cordoning, keeping it");
                return pool.cordon(&node, false).await;
            }
            info!(
                "node autoscaler: {} -> {} nodes, terminating empty node {node} ({instance})",
                nodes.len(),
                nodes.len() - 1
            );
            pool.terminate(&instance).await?;
            terminated.insert(instance, Instant::now());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn node(name: &str, cordoned: bool, workers: usize) -> Node {
        Node {
            name: name.into(),
            instance: Some(format!("i-{name}")),
            cordoned,
            workers,
            age: MIN_NODE_AGE,
        }
    }

    fn group(desired: usize) -> Nodegroup {
        Nodegroup {
            desired,
            max: 5,
            active: true,
            asg: "asg".into(),
            instances: ["i-a", "i-b", "i-c"].map(String::from).into(),
        }
    }

    #[test]
    fn it_grows_the_group_and_raises_its_maximum_when_needed() {
        assert_eq!(
            node_step(2, &group(1), &[node("a", false, 1)], 1),
            NodeStep::Grow { desired: 2, max: 5 }
        );
        assert_eq!(
            node_step(7, &group(5), &[], 0),
            NodeStep::Grow { desired: 7, max: 7 }
        );
        let updating = Nodegroup {
            active: false,
            ..group(1)
        };
        assert_eq!(node_step(3, &updating, &[], 0), NodeStep::Hold);
    }

    #[test]
    fn a_group_degraded_only_by_failed_launches_accepts_changes() {
        let group = |status: &str, codes: &[&str]| {
            let issues: Vec<Value> = codes.iter().map(|code| json!({"code": code})).collect();
            json!({"status": status, "health": {"issues": issues}})
        };
        assert!(accepts_changes(&group("ACTIVE", &[])));
        assert!(accepts_changes(&group(
            "DEGRADED",
            &["AsgInstanceLaunchFailures", "AsgInstanceLaunchFailures"]
        )));
        assert!(!accepts_changes(&group(
            "DEGRADED",
            &["AsgInstanceLaunchFailures", "IamNodeRoleNotFound"]
        )));
        assert!(!accepts_changes(&group("DEGRADED", &[])));
        assert!(!accepts_changes(&json!({"status": "DEGRADED"})));
        assert!(!accepts_changes(&group(
            "UPDATING",
            &["AsgInstanceLaunchFailures"]
        )));
    }

    #[test]
    fn an_empty_node_is_removed_while_the_group_cannot_launch_the_rest() {
        let nodes = [node("a", false, 1), node("b", false, 0)];
        assert_eq!(
            node_step(1, &group(5), &nodes, 0),
            NodeStep::Remove {
                node: "b".into(),
                instance: "i-b".into()
            }
        );
    }

    #[test]
    fn it_removes_only_an_empty_node_and_prefers_a_cordoned_one() {
        let nodes = [node("a", false, 1), node("b", false, 0), node("c", true, 0)];
        assert_eq!(
            node_step(1, &group(3), &nodes, 0),
            NodeStep::Remove {
                node: "c".into(),
                instance: "i-c".into()
            }
        );
        let busy = [node("a", false, 1), node("b", false, 1)];
        assert_eq!(node_step(1, &group(2), &busy, 0), NodeStep::Hold);
    }

    #[test]
    fn it_keeps_the_nodes_while_a_worker_waits_for_one() {
        let nodes = [node("a", false, 1), node("b", false, 0)];
        assert_eq!(node_step(1, &group(2), &nodes, 1), NodeStep::Hold);
        assert_eq!(node_step(2, &group(2), &nodes, 0), NodeStep::Hold);
    }

    #[test]
    fn a_cordoned_node_is_uncordoned_when_the_workers_need_it() {
        let nodes = [node("a", false, 1), node("b", true, 0)];
        assert_eq!(
            node_step(2, &group(2), &nodes, 1),
            NodeStep::Uncordon("b".into())
        );
    }

    #[test]
    fn a_node_whose_instance_left_the_group_keeps_its_workers_waiting() {
        let gone = Node {
            instance: Some("i-gone".into()),
            ..node("gone", false, 1)
        };
        let nodes = [node("a", false, 1), gone, node("b", false, 0)];
        assert_eq!(node_step(2, &group(2), &nodes, 0), NodeStep::Hold);
    }

    #[test]
    fn a_young_empty_node_is_kept() {
        let young = Node {
            age: MIN_NODE_AGE - Duration::from_secs(1),
            ..node("b", false, 0)
        };
        let nodes = [node("a", false, 1), young];
        assert_eq!(node_step(1, &group(2), &nodes, 0), NodeStep::Hold);
    }

    #[test]
    fn the_sizes_come_from_the_auto_scaling_group() {
        let body = r#"<DescribeAutoScalingGroupsResponse xmlns="http://autoscaling.amazonaws.com/doc/2011-01-01/">
  <DescribeAutoScalingGroupsResult>
    <AutoScalingGroups>
      <member>
        <AutoScalingGroupName>eks-rbe-workers</AutoScalingGroupName>
        <MinSize>0</MinSize>
        <MaxSize>5</MaxSize>
        <DesiredCapacity>0</DesiredCapacity>
        <Instances>
          <member>
            <LifecycleState>Terminating:Wait</LifecycleState>
            <InstanceId>i-0032bd3c0a73eb323</InstanceId>
            <HealthStatus>Healthy</HealthStatus>
            <AvailabilityZoneId>use1-az2</AvailabilityZoneId>
            <InstanceType>c7gd.2xlarge</InstanceType>
            <LaunchTemplate>
              <LaunchTemplateId>lt-05c97607f69ce7c43</LaunchTemplateId>
              <Version>1</Version>
              <LaunchTemplateName>eks-bad0ae6d-6483-d7ab-1719-b1a1bd2842ab</LaunchTemplateName>
            </LaunchTemplate>
            <ProtectedFromScaleIn>false</ProtectedFromScaleIn>
            <AvailabilityZone>us-east-1a</AvailabilityZone>
          </member>
          <member>
            <LifecycleState>InService</LifecycleState>
            <InstanceId>i-0b1cb5f17a573de36</InstanceId>
            <HealthStatus>Healthy</HealthStatus>
            <AvailabilityZoneId>use1-az5</AvailabilityZoneId>
            <InstanceType>c7gd.2xlarge</InstanceType>
            <LaunchTemplate>
              <LaunchTemplateId>lt-05c97607f69ce7c43</LaunchTemplateId>
              <Version>1</Version>
              <LaunchTemplateName>eks-bad0ae6d-6483-d7ab-1719-b1a1bd2842ab</LaunchTemplateName>
            </LaunchTemplate>
            <ProtectedFromScaleIn>false</ProtectedFromScaleIn>
            <AvailabilityZone>us-east-1f</AvailabilityZone>
          </member>
          <member>
            <InstanceId>i-0790d44b6ddc57b10</InstanceId>
            <LifecycleState>Pending:Wait</LifecycleState>
          </member>
        </Instances>
      </member>
    </AutoScalingGroups>
  </DescribeAutoScalingGroupsResult>
</DescribeAutoScalingGroupsResponse>"#;
        assert_eq!(xml_number(body, "DesiredCapacity"), Some(0));
        assert_eq!(xml_number(body, "MaxSize"), Some(5));
        assert_eq!(xml_number("<Error/>", "MaxSize"), None);
        assert_eq!(
            xml_running_instances(body),
            ["i-0b1cb5f17a573de36", "i-0790d44b6ddc57b10"]
                .map(String::from)
                .into()
        );
    }

    #[derive(Default)]
    struct FakePool {
        replicas: usize,
        nodes: Mutex<Vec<Node>>,
        worker_lands_on_cordon: bool,
        calls: Mutex<Vec<String>>,
    }

    impl NodePool for FakePool {
        async fn replicas(&self) -> anyhow::Result<usize> {
            Ok(self.replicas)
        }
        async fn nodegroup(&self) -> anyhow::Result<Nodegroup> {
            let nodes = self.nodes.lock().unwrap();
            Ok(Nodegroup {
                instances: nodes.iter().filter_map(|n| n.instance.clone()).collect(),
                ..group(nodes.len())
            })
        }
        async fn nodes(&self) -> anyhow::Result<(Vec<Node>, usize)> {
            Ok((self.nodes.lock().unwrap().clone(), 0))
        }
        async fn grow(
            &self,
            _group: &Nodegroup,
            desired: usize,
            _max: usize,
        ) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push(format!("grow {desired}"));
            Ok(())
        }
        async fn cordon(&self, name: &str, cordoned: bool) -> anyhow::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("cordon {name} {cordoned}"));
            let mut nodes = self.nodes.lock().unwrap();
            let node = nodes.iter_mut().find(|n| n.name == name).unwrap();
            node.cordoned = cordoned;
            if cordoned && self.worker_lands_on_cordon {
                node.workers = 1;
            }
            Ok(())
        }
        async fn terminate(&self, instance: &str) -> anyhow::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("terminate {instance}"));
            Ok(())
        }
    }

    fn config() -> NodegroupConfig {
        NodegroupConfig {
            cluster: "c".into(),
            nodegroup: "ng".into(),
            workers_per_node: 1,
            namespace: "ns".into(),
            pod_selector: "app=rbe-worker".into(),
        }
    }

    #[tokio::test]
    async fn an_empty_node_is_cordoned_terminated_and_then_ignored() {
        let pool = FakePool {
            replicas: 1,
            nodes: Mutex::new(vec![node("a", false, 1), node("b", false, 0)]),
            ..Default::default()
        };
        let mut terminated = HashMap::new();
        tick(&config(), &pool, &mut terminated, &Metrics::new())
            .await
            .unwrap();
        tick(&config(), &pool, &mut terminated, &Metrics::new())
            .await
            .unwrap();
        assert_eq!(
            *pool.calls.lock().unwrap(),
            ["cordon b true", "terminate i-b"]
        );
    }

    #[tokio::test]
    async fn a_node_that_gets_a_worker_while_cordoning_is_kept() {
        let pool = FakePool {
            replicas: 1,
            nodes: Mutex::new(vec![node("a", false, 1), node("b", false, 0)]),
            worker_lands_on_cordon: true,
            ..Default::default()
        };
        tick(&config(), &pool, &mut HashMap::new(), &Metrics::new())
            .await
            .unwrap();
        assert_eq!(
            *pool.calls.lock().unwrap(),
            ["cordon b true", "cordon b false"]
        );
    }
}
