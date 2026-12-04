//! Spot metrics of the EKS cluster `FERRIS_SPOT_EKS_CLUSTER`.
//!
//! While this replica leads, every minute it lists the cluster's managed node
//! groups and, for each SPOT one, the instances of its Auto Scaling group and
//! the group's scaling activities. A finished activity that took an instance
//! out of service counts as a termination, its reason read from the
//! activity's cause and its lifetime from the launch activity of the same
//! instance; a launch that did not succeed counts as a launch failure. Every
//! five minutes it reads the current spot price of the groups' instance types
//! in every zone, and once a day their on-demand price.
//!
//! Only activities that finish while this replica leads count, so a leader
//! change loses those that finish in between. Every call is read-only, and
//! one that fails, a missing IAM permission included, is logged at most once
//! an hour and leaves the rest of the metrics running.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tracing::{error, info, warn};

use super::aws::{xml_items, xml_text, Aws};
use rbe_core::role::Role;
use rbe_metrics::Metrics;

const INTERVAL: Duration = Duration::from_secs(60);
/// EC2 updates spot prices at most a few times a day.
const PRICE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const ONDEMAND_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);
const LOG_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Instances listed by no group for this long are forgotten.
const FORGET_INSTANCE: TimeDelta = TimeDelta::days(1);
/// Launch times are kept this long for instances still in service.
const FORGET_LAUNCH: TimeDelta = TimeDelta::days(14);

/// A SPOT managed node group and its Auto Scaling group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotGroup {
    pub nodegroup: String,
    pub asg: String,
    pub instance_types: Vec<String>,
}

/// An instance of an Auto Scaling group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    pub id: String,
    pub instance_type: String,
    pub zone: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    Launch,
    Terminate,
}

/// A scaling activity that launched or terminated an instance.
#[derive(Debug, Clone, PartialEq)]
pub struct Activity {
    pub id: String,
    pub kind: ActivityKind,
    pub instance: Option<String>,
    pub cause: String,
    pub status: String,
    pub message: String,
    pub zone: Option<String>,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
}

/// An instance a group lost.
#[derive(Debug, Clone, PartialEq)]
pub struct Termination {
    pub instance: String,
    pub reason: &'static str,
    pub instance_type: String,
    pub zone: String,
    pub lifetime: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Terminated(Termination),
    LaunchFailed(&'static str),
}

/// The group described by a `DescribeNodegroup` `nodegroup` object, when it
/// runs on spot.
pub fn spot_group(nodegroup: &Value) -> Option<SpotGroup> {
    if nodegroup["capacityType"] != "SPOT" {
        return None;
    }
    Some(SpotGroup {
        nodegroup: nodegroup["nodegroupName"].as_str()?.to_string(),
        asg: nodegroup["resources"]["autoScalingGroups"][0]["name"]
            .as_str()?
            .to_string(),
        instance_types: nodegroup["instanceTypes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect(),
    })
}

/// The instances of a `DescribeAutoScalingGroups` response.
pub fn parse_instances(xml: &str) -> Vec<Instance> {
    xml_items(xml, "Instances", "member")
        .into_iter()
        .filter_map(|member| {
            Some(Instance {
                id: xml_text(member, "InstanceId")?,
                instance_type: xml_text(member, "InstanceType")?,
                zone: xml_text(member, "AvailabilityZone")?,
            })
        })
        .collect()
}

fn timestamp(text: Option<String>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&text?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// The launches and terminations of a `DescribeScalingActivities` response.
pub fn parse_activities(xml: &str) -> Vec<Activity> {
    xml_items(xml, "Activities", "member")
        .into_iter()
        .filter_map(|member| {
            let description = xml_text(member, "Description")?;
            let kind = if description.starts_with("Launching") {
                ActivityKind::Launch
            } else if description.starts_with("Terminating") {
                ActivityKind::Terminate
            } else {
                return None;
            };
            Some(Activity {
                id: xml_text(member, "ActivityId")?,
                kind,
                instance: description
                    .split_whitespace()
                    .find(|word| word.starts_with("i-"))
                    .map(|word| word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()))
                    .map(str::to_string),
                cause: xml_text(member, "Cause").unwrap_or_default(),
                status: xml_text(member, "StatusCode").unwrap_or_default(),
                message: xml_text(member, "StatusMessage").unwrap_or_default(),
                zone: xml_text(member, "Details")
                    .and_then(|details| serde_json::from_str::<Value>(&details).ok())
                    .and_then(|details| details["Availability Zone"].as_str().map(str::to_string)),
                start: timestamp(xml_text(member, "StartTime"))?,
                end: timestamp(xml_text(member, "EndTime")),
            })
        })
        .collect()
}

/// Why an instance was taken out of service, from the activity's cause.
pub fn termination_reason(cause: &str) -> &'static str {
    if cause.contains("Spot Instance interruption") {
        "interruption"
    } else if cause.contains("rebalance recommendation") {
        "rebalance"
    } else if cause.contains("balance instances in zones") {
        "az_rebalance"
    } else if cause.contains("health check") {
        "unhealthy"
    } else if cause.contains("user request, shrinking") {
        "requested"
    } else if cause.contains("difference between desired and actual capacity, shrinking") {
        "scale_in"
    } else {
        "other"
    }
}

/// Why a launch failed, from the activity's status message.
pub fn launch_failure_reason(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if message.contains("limit") || message.contains("quota") {
        "quota"
    } else if message.contains("capacity") {
        "capacity"
    } else {
        "other"
    }
}

/// `(instance_type, zone, dollars per hour)` of a `DescribeSpotPriceHistory`
/// response, the most recent price of each pair.
pub fn parse_spot_prices(xml: &str) -> Vec<(String, String, f64)> {
    let mut prices: BTreeMap<(String, String), f64> = BTreeMap::new();
    for item in xml_items(xml, "spotPriceHistorySet", "item") {
        let (Some(instance_type), Some(zone), Some(price)) = (
            xml_text(item, "instanceType"),
            xml_text(item, "availabilityZone"),
            xml_text(item, "spotPrice").and_then(|p| p.parse::<f64>().ok()),
        ) else {
            continue;
        };
        prices.entry((instance_type, zone)).or_insert(price);
    }
    prices.into_iter().map(|((t, z), p)| (t, z, p)).collect()
}

/// The hourly USD price of the first product of a `GetProducts` response.
pub fn parse_ondemand(body: &str) -> Option<f64> {
    let response: Value = serde_json::from_str(body).ok()?;
    let product: Value = serde_json::from_str(response["PriceList"].get(0)?.as_str()?).ok()?;
    product["terms"]["OnDemand"].as_object()?.values().next()?["priceDimensions"]
        .as_object()?
        .values()
        .next()?["pricePerUnit"]["USD"]
        .as_str()?
        .parse()
        .ok()
}

/// What the groups' activities have reported so far.
#[derive(Debug)]
pub struct Tracker {
    since: DateTime<Utc>,
    counted: HashMap<String, HashSet<String>>,
    launched: HashMap<String, DateTime<Utc>>,
    placement: HashMap<String, (String, String, DateTime<Utc>)>,
}

impl Tracker {
    /// A tracker counting the activities that finish from `since` on.
    pub fn new(since: DateTime<Utc>) -> Self {
        Self {
            since,
            counted: HashMap::new(),
            launched: HashMap::new(),
            placement: HashMap::new(),
        }
    }

    /// The events among the latest `activities` of `asg` not reported yet,
    /// given the group's `instances` now.
    pub fn observe(
        &mut self,
        asg: &str,
        instances: &[Instance],
        activities: &[Activity],
        now: DateTime<Utc>,
    ) -> Vec<Event> {
        for instance in instances {
            self.placement.insert(
                instance.id.clone(),
                (instance.instance_type.clone(), instance.zone.clone(), now),
            );
        }
        for activity in activities {
            if let (ActivityKind::Launch, "Successful", Some(id)) =
                (activity.kind, activity.status.as_str(), &activity.instance)
            {
                self.launched.entry(id.clone()).or_insert(activity.start);
            }
        }
        let counted = self.counted.entry(asg.to_string()).or_default();
        let mut finished = HashSet::new();
        let mut events = Vec::new();
        for activity in activities {
            let Some(end) = activity.end else {
                continue;
            };
            finished.insert(activity.id.clone());
            if end < self.since || counted.contains(&activity.id) {
                continue;
            }
            match (activity.kind, activity.status.as_str()) {
                (ActivityKind::Terminate, "Successful") => {
                    let id = activity.instance.clone().unwrap_or_default();
                    let (instance_type, zone) = match self.placement.remove(&id) {
                        Some((instance_type, zone, _)) => (instance_type, zone),
                        None => (
                            "unknown".to_string(),
                            activity.zone.clone().unwrap_or_else(|| "unknown".into()),
                        ),
                    };
                    let lifetime = self
                        .launched
                        .remove(&id)
                        .and_then(|launched| (activity.start - launched).to_std().ok());
                    events.push(Event::Terminated(Termination {
                        instance: id,
                        reason: termination_reason(&activity.cause),
                        instance_type,
                        zone,
                        lifetime,
                    }));
                }
                (ActivityKind::Launch, "Failed" | "Cancelled") => {
                    events.push(Event::LaunchFailed(launch_failure_reason(
                        &activity.message,
                    )));
                }
                _ => {}
            }
        }
        *counted = finished;
        self.launched.retain(|_, at| now - *at < FORGET_LAUNCH);
        self.placement
            .retain(|_, (_, _, seen)| now - *seen < FORGET_INSTANCE);
        events
    }
}

/// Starts the spot metrics when `FERRIS_SPOT_EKS_CLUSTER` names the cluster.
pub(crate) fn spawn_from_env(role: Role, metrics: Arc<Metrics>) {
    let Some(cluster) = rbe_core::env::non_empty("FERRIS_SPOT_EKS_CLUSTER") else {
        return;
    };
    match Aws::from_env() {
        Ok(aws) => {
            tokio::spawn(run(cluster, aws, role, metrics));
        }
        Err(e) => error!("spot metrics disabled: {e:#}"),
    }
}

async fn run(cluster: String, aws: Aws, role: Role, metrics: Arc<Metrics>) {
    let mut exporter: Option<Exporter> = None;
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if !role.is_leader() {
            if exporter.take().is_some() {
                metrics.clear_spot();
            }
            continue;
        }
        let exporter = exporter.get_or_insert_with(|| {
            info!("spot metrics: watching the spot node groups of {cluster}");
            Exporter::new(Utc::now())
        });
        exporter.tick(&aws, &cluster, &metrics).await;
    }
}

/// Failed calls, logged at most once an hour per call.
#[derive(Default)]
struct Failures(HashMap<&'static str, Instant>);

impl Failures {
    fn check<T>(&mut self, call: &'static str, result: anyhow::Result<T>) -> Option<T> {
        match result {
            Ok(value) => {
                if self.0.remove(call).is_some() {
                    info!("spot metrics: {call} works again");
                }
                Some(value)
            }
            Err(e) => {
                if self
                    .0
                    .get(call)
                    .is_none_or(|at| at.elapsed() >= LOG_INTERVAL)
                {
                    warn!("spot metrics: {call}: {e:#}");
                    self.0.insert(call, Instant::now());
                }
                None
            }
        }
    }
}

struct Exporter {
    tracker: Tracker,
    failures: Failures,
    prices_read: Option<Instant>,
    ondemand_read: HashMap<String, (Instant, bool)>,
}

impl Exporter {
    fn new(since: DateTime<Utc>) -> Self {
        Self {
            tracker: Tracker::new(since),
            failures: Failures::default(),
            prices_read: None,
            ondemand_read: HashMap::new(),
        }
    }

    async fn tick(&mut self, aws: &Aws, cluster: &str, metrics: &Metrics) {
        let Some(groups) = self
            .failures
            .check("DescribeNodegroup", spot_groups(aws, cluster).await)
        else {
            return;
        };
        let mut counts: BTreeMap<(String, String, String), usize> = BTreeMap::new();
        let mut types: BTreeSet<String> = BTreeSet::new();
        for group in &groups {
            types.extend(group.instance_types.iter().cloned());
            let instances = self
                .failures
                .check(
                    "DescribeAutoScalingGroups",
                    instances(aws, &group.asg).await,
                )
                .unwrap_or_default();
            for instance in &instances {
                types.insert(instance.instance_type.clone());
                *counts
                    .entry((
                        group.nodegroup.clone(),
                        instance.instance_type.clone(),
                        instance.zone.clone(),
                    ))
                    .or_default() += 1;
            }
            let Some(activities) = self.failures.check(
                "DescribeScalingActivities",
                activities(aws, &group.asg).await,
            ) else {
                continue;
            };
            for event in self
                .tracker
                .observe(&group.asg, &instances, &activities, Utc::now())
            {
                record(metrics, &group.nodegroup, event);
            }
        }
        let counts: Vec<(&str, &str, &str, usize)> = counts
            .iter()
            .map(|((g, t, z), n)| (g.as_str(), t.as_str(), z.as_str(), *n))
            .collect();
        metrics.set_spot_instances(&counts);
        self.read_prices(aws, metrics, &types).await;
    }

    async fn read_prices(&mut self, aws: &Aws, metrics: &Metrics, types: &BTreeSet<String>) {
        if types.is_empty() {
            return;
        }
        if self
            .prices_read
            .is_none_or(|at| at.elapsed() >= PRICE_INTERVAL)
        {
            self.prices_read = Some(Instant::now());
            if let Some(prices) = self
                .failures
                .check("DescribeSpotPriceHistory", spot_prices(aws, types).await)
            {
                for (instance_type, zone, price) in prices {
                    metrics.set_spot_price(&instance_type, &zone, price);
                }
            }
        }
        for instance_type in types {
            let due = self
                .ondemand_read
                .get(instance_type)
                .is_none_or(|(at, ok)| {
                    at.elapsed()
                        >= if *ok {
                            ONDEMAND_INTERVAL
                        } else {
                            RETRY_INTERVAL
                        }
                });
            if !due {
                continue;
            }
            let price = self
                .failures
                .check("GetProducts", ondemand_price(aws, instance_type).await);
            if let Some(price) = price {
                metrics.set_ondemand_price(instance_type, price);
            }
            self.ondemand_read
                .insert(instance_type.clone(), (Instant::now(), price.is_some()));
        }
    }
}

fn record(metrics: &Metrics, nodegroup: &str, event: Event) {
    match event {
        Event::Terminated(t) => {
            info!(
                "spot metrics: {nodegroup} lost {} ({}, {}) after {}: {}",
                t.instance,
                t.instance_type,
                t.zone,
                t.lifetime.map_or("unknown time".to_string(), |l| format!(
                    "{} min",
                    l.as_secs() / 60
                )),
                t.reason
            );
            metrics.record_spot_termination(
                nodegroup,
                t.reason,
                &t.instance_type,
                &t.zone,
                t.lifetime,
            );
        }
        Event::LaunchFailed(reason) => {
            info!("spot metrics: {nodegroup} failed a launch: {reason}");
            metrics.record_spot_launch_failure(nodegroup, reason);
        }
    }
}

async fn spot_groups(aws: &Aws, cluster: &str) -> anyhow::Result<Vec<SpotGroup>> {
    let base = format!(
        "https://eks.{}.amazonaws.com/clusters/{cluster}/node-groups",
        aws.region
    );
    let (status, body) = aws.call("eks", Method::GET, base.clone(), None).await?;
    anyhow::ensure!(status == StatusCode::OK, "ListNodegroups: {status} {body}");
    let names: Vec<String> = serde_json::from_str::<Value>(&body)?["nodegroups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str().map(str::to_string))
        .collect();
    let mut groups = Vec::new();
    for name in names {
        let (status, body) = aws
            .call("eks", Method::GET, format!("{base}/{name}"), None)
            .await?;
        anyhow::ensure!(
            status == StatusCode::OK,
            "DescribeNodegroup {name}: {status} {body}"
        );
        groups.extend(spot_group(
            &serde_json::from_str::<Value>(&body)?["nodegroup"],
        ));
    }
    Ok(groups)
}

async fn instances(aws: &Aws, asg: &str) -> anyhow::Result<Vec<Instance>> {
    let body = aws
        .query(
            "autoscaling",
            format!(
                "Action=DescribeAutoScalingGroups&Version=2011-01-01\
                 &AutoScalingGroupNames.member.1={asg}"
            ),
        )
        .await?;
    Ok(parse_instances(&body))
}

async fn activities(aws: &Aws, asg: &str) -> anyhow::Result<Vec<Activity>> {
    let body = aws
        .query(
            "autoscaling",
            format!(
                "Action=DescribeScalingActivities&Version=2011-01-01\
                 &AutoScalingGroupName={asg}&MaxRecords=100"
            ),
        )
        .await?;
    Ok(parse_activities(&body))
}

async fn spot_prices(
    aws: &Aws,
    types: &BTreeSet<String>,
) -> anyhow::Result<Vec<(String, String, f64)>> {
    let mut form = format!(
        "Action=DescribeSpotPriceHistory&Version=2016-11-15\
         &ProductDescription.1=Linux%2FUNIX&MaxResults=1000&StartTime={}",
        Utc::now().format("%Y-%m-%dT%H%%3A%M%%3A%SZ")
    );
    for (n, instance_type) in types.iter().enumerate() {
        form.push_str(&format!("&InstanceType.{}={instance_type}", n + 1));
    }
    Ok(parse_spot_prices(&aws.query("ec2", form).await?))
}

async fn ondemand_price(aws: &Aws, instance_type: &str) -> anyhow::Result<f64> {
    let filters: Vec<Value> = [
        ("instanceType", instance_type),
        ("regionCode", aws.region.as_str()),
        ("operatingSystem", "Linux"),
        ("tenancy", "Shared"),
        ("preInstalledSw", "NA"),
        ("capacitystatus", "Used"),
    ]
    .into_iter()
    .map(|(field, value)| json!({"Type": "TERM_MATCH", "Field": field, "Value": value}))
    .collect();
    let body = aws
        .pricing(json!({"ServiceCode": "AmazonEC2", "Filters": filters, "MaxResults": 1}))
        .await?;
    parse_ondemand(&body)
        .ok_or_else(|| anyhow::anyhow!("no on-demand price for {instance_type}: {body}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        timestamp(Some(text.to_string())).unwrap()
    }

    const ACTIVITIES: &str = r#"<DescribeScalingActivitiesResponse xmlns="http://autoscaling.amazonaws.com/doc/2011-01-01/">
  <DescribeScalingActivitiesResult>
    <Activities>
      <member>
        <ActivityId>t2</ActivityId>
        <Description>Terminating EC2 instance: i-0aaa</Description>
        <Cause>At 2026-10-24T10:01:00Z instance i-0aaa was taken out of service in response to an EC2 Spot Instance interruption notice.</Cause>
        <StartTime>2026-10-24T10:01:00.100Z</StartTime>
        <EndTime>2026-10-24T10:03:00.100Z</EndTime>
        <StatusCode>Successful</StatusCode>
        <Details>{&quot;Availability Zone&quot;:&quot;us-east-1a&quot;}</Details>
      </member>
      <member>
        <ActivityId>t1</ActivityId>
        <Description>Terminating EC2 instance: i-0bbb</Description>
        <Cause>At 2026-10-24T09:30:00Z an instance was taken out of service in response to an EC2 instance rebalance recommendation.</Cause>
        <StartTime>2026-10-24T09:30:00Z</StartTime>
        <StatusCode>InProgress</StatusCode>
        <Details>{&quot;Availability Zone&quot;:&quot;us-east-1f&quot;}</Details>
      </member>
      <member>
        <ActivityId>f1</ActivityId>
        <Description>Launching a new EC2 instance.  Status Reason: There is no Spot capacity available that matches your request.</Description>
        <Cause>At 2026-10-24T09:20:00Z an instance was started in response to a difference between desired and actual capacity, increasing the capacity from 0 to 1.</Cause>
        <StartTime>2026-10-24T09:20:00Z</StartTime>
        <EndTime>2026-10-24T09:20:05Z</EndTime>
        <StatusCode>Failed</StatusCode>
        <StatusMessage>There is no Spot capacity available that matches your request.</StatusMessage>
      </member>
      <member>
        <ActivityId>l1</ActivityId>
        <Description>Launching a new EC2 instance: i-0aaa</Description>
        <Cause>At 2026-10-24T09:00:00Z an instance was started in response to a difference between desired and actual capacity, increasing the capacity from 0 to 1.</Cause>
        <StartTime>2026-10-24T09:00:00Z</StartTime>
        <EndTime>2026-10-24T09:00:30Z</EndTime>
        <StatusCode>Successful</StatusCode>
      </member>
    </Activities>
  </DescribeScalingActivitiesResult>
</DescribeScalingActivitiesResponse>"#;

    #[test]
    fn activities_are_parsed_with_their_instance_and_zone() {
        let activities = parse_activities(ACTIVITIES);
        assert_eq!(activities.len(), 4);
        assert_eq!(activities[0].kind, ActivityKind::Terminate);
        assert_eq!(activities[0].instance.as_deref(), Some("i-0aaa"));
        assert_eq!(activities[0].zone.as_deref(), Some("us-east-1a"));
        assert_eq!(activities[1].end, None);
        assert_eq!(activities[2].instance, None);
        assert_eq!(activities[3].kind, ActivityKind::Launch);
    }

    #[test]
    fn terminations_are_classified_by_their_cause() {
        for (cause, reason) in [
            ("instance i-1 was taken out of service in response to an EC2 Spot Instance interruption notice.", "interruption"),
            ("an instance was taken out of service in response to an EC2 instance rebalance recommendation.", "rebalance"),
            ("instances were launched to balance instances in zones us-east-1a us-east-1f with other zones resulting in more than desired number of instances in the group. At T an instance was taken out of service in response to a difference between desired and actual capacity, shrinking the capacity from 3 to 2.", "az_rebalance"),
            ("an instance was taken out of service in response to an EC2 health check indicating it has been terminated or stopped.", "unhealthy"),
            ("instance i-1 was taken out of service in response to a user request, shrinking the capacity from 2 to 1.", "requested"),
            ("a user request update of AutoScalingGroup constraints to min: 0, max: 5, desired: 1 changing the desired capacity from 2 to 1. At T an instance was taken out of service in response to a difference between desired and actual capacity, shrinking the capacity from 2 to 1.", "scale_in"),
            ("something new", "other"),
        ] {
            assert_eq!(termination_reason(cause), reason, "{cause}");
        }
        assert_eq!(
            launch_failure_reason("There is no Spot capacity available that matches your request."),
            "capacity"
        );
        assert_eq!(
            launch_failure_reason(
                "You have requested more vCPU capacity than your current vCPU limit"
            ),
            "quota"
        );
        assert_eq!(
            launch_failure_reason("Max spot instance count exceeded, limit 20"),
            "quota"
        );
    }

    #[test]
    fn a_finished_activity_counts_once_with_the_instance_placement_and_lifetime() {
        let activities = parse_activities(ACTIVITIES);
        let instances = vec![Instance {
            id: "i-0aaa".into(),
            instance_type: "m6g.4xlarge".into(),
            zone: "us-east-1a".into(),
        }];
        let mut tracker = Tracker::new(at("2026-10-24T09:10:00Z"));
        let events = tracker.observe("asg", &instances, &activities, at("2026-10-24T10:04:00Z"));
        assert_eq!(
            events,
            vec![
                Event::Terminated(Termination {
                    instance: "i-0aaa".into(),
                    reason: "interruption",
                    instance_type: "m6g.4xlarge".into(),
                    zone: "us-east-1a".into(),
                    lifetime: Some(Duration::from_millis(61 * 60 * 1000 + 100)),
                }),
                Event::LaunchFailed("capacity"),
            ]
        );
        assert!(tracker
            .observe("asg", &[], &activities, at("2026-10-24T10:05:00Z"))
            .is_empty());
    }

    #[test]
    fn activities_finished_before_the_tracker_started_do_not_count() {
        let activities = parse_activities(ACTIVITIES);
        let mut tracker = Tracker::new(at("2026-10-24T10:30:00Z"));
        assert!(tracker
            .observe("asg", &[], &activities, at("2026-10-24T10:31:00Z"))
            .is_empty());
    }

    #[test]
    fn a_termination_of_an_unseen_instance_keeps_the_zone_of_its_activity() {
        let activities = parse_activities(ACTIVITIES);
        let mut tracker = Tracker::new(at("2026-10-24T09:10:00Z"));
        let events = tracker.observe("asg", &[], &activities[..1], at("2026-10-24T10:04:00Z"));
        assert_eq!(
            events,
            vec![Event::Terminated(Termination {
                instance: "i-0aaa".into(),
                reason: "interruption",
                instance_type: "unknown".into(),
                zone: "us-east-1a".into(),
                lifetime: None,
            })]
        );
    }

    #[test]
    fn instances_come_from_the_instances_list_only() {
        let xml = "<DescribeAutoScalingGroupsResult><AutoScalingGroups><member>\
            <AvailabilityZones><member>us-east-1a</member></AvailabilityZones>\
            <Instances><member><InstanceId>i-1</InstanceId><InstanceType>m6g.4xlarge</InstanceType>\
            <AvailabilityZone>us-east-1a</AvailabilityZone><LaunchTemplate><Version>2</Version></LaunchTemplate>\
            </member></Instances>\
            <Tags><member><Key>eks:nodegroup-name</Key></member></Tags>\
            </member></AutoScalingGroups></DescribeAutoScalingGroupsResult>";
        assert_eq!(
            parse_instances(xml),
            vec![Instance {
                id: "i-1".into(),
                instance_type: "m6g.4xlarge".into(),
                zone: "us-east-1a".into(),
            }]
        );
    }

    #[test]
    fn spot_prices_keep_the_latest_price_of_each_type_and_zone() {
        let xml = "<DescribeSpotPriceHistoryResponse><spotPriceHistorySet>\
            <item><instanceType>r6g.2xlarge</instanceType><productDescription>Linux/UNIX</productDescription>\
            <spotPrice>0.150400</spotPrice><timestamp>2026-10-24T16:00:00.000Z</timestamp><availabilityZone>us-east-1b</availabilityZone></item>\
            <item><instanceType>r6g.2xlarge</instanceType><productDescription>Linux/UNIX</productDescription>\
            <spotPrice>0.150500</spotPrice><timestamp>2026-10-24T11:00:00.000Z</timestamp><availabilityZone>us-east-1b</availabilityZone></item>\
            <item><instanceType>r6g.2xlarge</instanceType><productDescription>Linux/UNIX</productDescription>\
            <spotPrice>0.143000</spotPrice><timestamp>2026-10-24T15:00:00.000Z</timestamp><availabilityZone>us-east-1a</availabilityZone></item>\
            </spotPriceHistorySet><nextToken/></DescribeSpotPriceHistoryResponse>";
        assert_eq!(
            parse_spot_prices(xml),
            vec![
                ("r6g.2xlarge".into(), "us-east-1a".into(), 0.143),
                ("r6g.2xlarge".into(), "us-east-1b".into(), 0.1504),
            ]
        );
    }

    #[test]
    fn the_ondemand_price_comes_from_the_first_product() {
        let product = json!({"terms": {"OnDemand": {"X.JRTCKXETXF": {"priceDimensions": {
            "X.JRTCKXETXF.6YS6EN2CT7": {"unit": "Hrs", "pricePerUnit": {"USD": "0.6160000000"}}}}}}});
        let body =
            json!({"FormatVersion": "aws_v1", "PriceList": [product.to_string()]}).to_string();
        assert_eq!(parse_ondemand(&body), Some(0.616));
        assert_eq!(parse_ondemand(r#"{"PriceList": []}"#), None);
    }

    #[test]
    fn only_spot_node_groups_are_watched() {
        let group = json!({
            "nodegroupName": "ci-producer-g2",
            "capacityType": "SPOT",
            "instanceTypes": ["r6g.2xlarge", "m6g.4xlarge"],
            "resources": {"autoScalingGroups": [{"name": "eks-ci-producer-g2-1"}]}
        });
        assert_eq!(
            spot_group(&group),
            Some(SpotGroup {
                nodegroup: "ci-producer-g2".into(),
                asg: "eks-ci-producer-g2-1".into(),
                instance_types: vec!["r6g.2xlarge".into(), "m6g.4xlarge".into()],
            })
        );
        assert_eq!(spot_group(&json!({"capacityType": "ON_DEMAND"})), None);
    }
}
