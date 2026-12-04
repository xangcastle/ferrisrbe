//! Patches, through the `rad` CLI of the node: `rad cob show` reads one as
//! JSON, `rad patch comment` writes the report on a revision.

use std::path::Path;

use serde_json::Value;
use tokio::process::Command;

use crate::board::fence;
use crate::config::Job;
use crate::run::Ended;
use crate::sandbox::Outcome;

/// A revision of a patch: its id and the commit it proposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub id: String,
    pub head: String,
}

/// The ids of every patch of `rid` (`rad cob list`).
pub async fn list(rad: &Path, rid: &str) -> anyhow::Result<Vec<String>> {
    let output = Command::new(rad)
        .args(["cob", "list", "--repo", rid, "--type", "xyz.radicle.patch"])
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "rad cob list: {}",
        failure(&output)
    );
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(String::from)
        .collect())
}

/// The Node ID of this node's identity (`rad self --nid`), the author of
/// every report it comments.
pub async fn node_id(rad: &Path) -> anyhow::Result<String> {
    let output = Command::new(rad).args(["self", "--nid"]).output().await?;
    anyhow::ensure!(
        output.status.success(),
        "rad self --nid: {}",
        failure(&output)
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The delegates of `rid`, as Node IDs (`rad inspect --identity`).
pub async fn delegates(rad: &Path, rid: &str) -> anyhow::Result<Vec<String>> {
    let output = Command::new(rad)
        .args(["inspect", rid, "--identity"])
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "rad inspect {rid}: {}",
        failure(&output)
    );
    Ok(parse_delegates(&serde_json::from_slice(&output.stdout)?))
}

fn parse_delegates(identity: &Value) -> Vec<String> {
    identity["delegates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|did| did.trim_start_matches("did:key:").to_string())
        .collect()
}

/// The Node ID of who wrote `comment`.
pub fn author(comment: &Value) -> Option<String> {
    comment["author"]
        .as_str()
        .or_else(|| comment["author"]["id"].as_str())
        .map(|id| id.trim_start_matches("did:key:").to_string())
}

/// Whether `revision` already carries the report on its head from `node`:
/// a restarted ferris-ci, going through the open patches again, does not
/// comment it twice.
pub fn reported(patch: &Value, revision: &Revision, node: &str) -> bool {
    let header = report_header(&revision.head);
    patch["revisions"][&revision.id]["discussion"]["comments"]
        .as_object()
        .into_iter()
        .flat_map(|comments| comments.values())
        .filter(|comment| comment.is_object())
        .any(|comment| {
            author(comment).as_deref() == Some(node)
                && comment["body"]
                    .as_str()
                    .is_some_and(|body| body.starts_with(&header))
        })
}

/// The first line of the report on `head`.
pub fn report_header(head: &str) -> String {
    let short = head.get(..7).unwrap_or(head);
    format!("ferris ci · `{short}`")
}

/// The patch `id` of `rid`, as `rad cob show` serializes it.
pub async fn show(rad: &Path, rid: &str, id: &str) -> anyhow::Result<Value> {
    let output = Command::new(rad)
        .args([
            "cob",
            "show",
            "--repo",
            rid,
            "--type",
            "xyz.radicle.patch",
            "--object",
            id,
        ])
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "rad cob show {id}: {}",
        failure(&output)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Why a `rad` command failed: its exit status and what it said. `rad`
/// prints its errors (`✗ Error: ...`) on stdout, so stderr alone is often
/// empty.
fn failure(output: &std::process::Output) -> String {
    let said = [&output.stderr, &output.stdout]
        .iter()
        .map(|stream| String::from_utf8_lossy(stream).trim().to_string())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    format!("{} ({})", said, output.status)
}

/// The newest revision of a draft or open patch; merged and archived ones
/// get no CI.
///
/// Newest is the last revision in the patch's `timeline`, the causal order
/// of its operations. Revision timestamps cannot tell: every revision of a
/// patch can carry the same one (1514817556000 on the demo and in
/// production, 2026-11-18), and the tie fell on the revision whose id sorts
/// last. Timestamps are only the fallback when there is no `timeline`.
pub fn revision_to_check(patch: &Value) -> Option<Revision> {
    let status = patch["state"]["status"].as_str()?;
    if !matches!(status, "draft" | "open") {
        return None;
    }
    let revisions = patch["revisions"].as_object()?;
    let live = |id: &&str| revisions.get(*id).is_some_and(Value::is_object);
    let newest = patch["timeline"]
        .as_array()
        .and_then(|timeline| timeline.iter().rev().filter_map(Value::as_str).find(live))
        .or_else(|| {
            revisions
                .iter()
                .filter(|(_, revision)| revision.is_object())
                .max_by_key(|(_, revision)| revision["timestamp"].as_u64().unwrap_or(0))
                .map(|(id, _)| id.as_str())
        })?;
    Some(Revision {
        id: newest.to_string(),
        head: revisions[newest]["oid"].as_str()?.to_string(),
    })
}

/// The comment under `header` for the outcomes of a revision's jobs: a line
/// per job, which [`crate::retry::not_passed`] reads back, then the logs of
/// those that failed.
pub fn report_under(header: &str, outcomes: &[(&Job, Ended)]) -> String {
    let mut lines = vec![header.to_string(), String::new()];
    let mut logs = Vec::new();
    for (job, ended) in outcomes {
        let emoji = match ended.outcome {
            Outcome::Passed => "✅",
            Outcome::Failed { .. } => "❌",
            Outcome::Error(_) | Outcome::Interrupted => "⚠️",
        };
        let mut line = format!("- {emoji} {} ({})", job.name, job.job);
        let detail = ended.detail().replace('\n', " ");
        if !detail.is_empty() {
            line.push_str(&format!(": {detail}"));
        }
        lines.push(line);
        if let Outcome::Failed { log_tail, .. } = &ended.outcome {
            if !log_tail.trim().is_empty() {
                let log = log_tail.trim_end();
                let fence = fence(log);
                logs.push(format!("{}:\n{fence}\n{log}\n{fence}", job.name));
            }
        }
    }
    if !logs.is_empty() {
        lines.push(String::new());
        lines.extend(logs);
    }
    lines.join("\n")
}

/// Comments `message` on the revision `revision` of `rid` and announces it.
pub async fn comment(rad: &Path, rid: &str, revision: &str, message: &str) -> anyhow::Result<()> {
    let output = Command::new(rad)
        .args([
            "patch",
            "comment",
            revision,
            "--repo",
            rid,
            "--message",
            message,
        ])
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "rad patch comment {revision}: {}",
        failure(&output)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn the_newest_revision_is_the_last_in_the_timeline_whatever_the_timestamps() {
        let revision = |oid: &str| json!({"oid": oid, "timestamp": 1514817556000u64});
        let patch = json!({
            "state": {"status": "open"},
            "revisions": {
                "a1e7843": revision("ec77791"),
                "afe149b": revision("6ecb653"),
                "fa94bf3": revision("3176232"),
                "ffffff0": null,
            },
            "timeline": ["a1e7843", "b0f7c7c", "fa94bf3", "954c2c6", "afe149b", "ffffff0"],
        });
        assert_eq!(
            revision_to_check(&patch),
            Some(Revision {
                id: "afe149b".into(),
                head: "6ecb653".into(),
            })
        );
    }

    #[test]
    fn a_revision_counts_as_reported_only_with_the_nodes_report_on_its_head() {
        let revision = Revision {
            id: "da79377".into(),
            head: "06ea42ed6ff99583c9859e2545061012813057f6".into(),
        };
        let with = |author: Value, body: &str| {
            json!({"revisions": {"da79377": {"discussion": {"comments": {
                "c0": null,
                "c1": {"author": author, "body": body},
            }}}}})
        };
        let node = "z6MkiwqJ";
        let report = "ferris ci · `06ea42e`\n\n- ✅ checkout (quality:build)";

        assert!(reported(&with(json!("z6MkiwqJ"), report), &revision, node));
        assert!(reported(
            &with(json!({"id": "did:key:z6MkiwqJ"}), report),
            &revision,
            node
        ));
        assert!(!reported(
            &with(json!("z6Mkother"), report),
            &revision,
            node
        ));
        assert!(!reported(
            &with(json!("z6MkiwqJ"), "ferris ci · `2962d24`"),
            &revision,
            node
        ));
        assert!(!reported(&json!({"revisions": {}}), &revision, node));
    }

    #[test]
    fn a_failure_reports_what_rad_printed_on_either_stream() {
        let output = |stdout: &str, stderr: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };
        let quiet_stderr = failure(&output("✗ Error: failed to open configuration file\n", ""));
        assert!(quiet_stderr.starts_with("✗ Error: failed to open configuration file ("));
        assert!(quiet_stderr.contains('1'), "{quiet_stderr}");
        assert_eq!(
            failure(&output("", "boom")),
            format!("boom ({})", std::process::ExitStatus::from_raw(1 << 8))
        );
    }

    fn patch(status: &str) -> Value {
        json!({
            "title": "feature change",
            "state": {"status": status},
            "revisions": {
                "4429806a": {"id": "4429806a", "oid": "e15f3d8d", "base": "f7e4b32b", "timestamp": 1000},
                "9c0ffee1": {"id": "9c0ffee1", "oid": "3a19cfd6", "base": "f7e4b32b", "timestamp": 2000},
                "deadbeef": null
            }
        })
    }

    #[test]
    fn the_newest_revision_of_an_open_patch_is_checked() {
        let expected = Some(Revision {
            id: "9c0ffee1".into(),
            head: "3a19cfd6".into(),
        });
        assert_eq!(revision_to_check(&patch("open")), expected);
        assert_eq!(revision_to_check(&patch("draft")), expected);
        assert_eq!(revision_to_check(&patch("merged")), None);
        assert_eq!(revision_to_check(&patch("archived")), None);
        assert_eq!(
            revision_to_check(&json!({"state": {"status": "open"}})),
            None
        );
    }

    #[test]
    fn the_report_lists_every_job_and_the_failures_logs() {
        let job = |name: &str| Job {
            name: name.into(),
            job: "quality:build".into(),
            command: vec!["true".into()],
            ttl_secs: None,
            retry: Default::default(),
        };
        let (check, build, lint) = (job("check"), job("build"), job("lint"));
        let outcomes = vec![
            (&check, Outcome::Passed),
            (
                &build,
                Outcome::Failed {
                    exit_code: Some(3),
                    reason: Some("Error".into()),
                    log_tail: "ERROR: boom\n".into(),
                },
            ),
            (&lint, Outcome::Error("timed out after 3600 s".into())),
        ];
        let outcomes: Vec<_> = outcomes
            .into_iter()
            .map(|(job, outcome)| (job, Ended::at_once(outcome)))
            .collect();
        assert_eq!(
            report_under(&report_header("3a19cfd60289b3e8"), &outcomes),
            "ferris ci · `3a19cfd`\n\n- ✅ check (quality:build)\n- ❌ build (quality:build): exit 3\n- ⚠️ lint (quality:build): timed out after 3600 s\n\nbuild:\n```\nERROR: boom\n```"
        );
    }

    #[test]
    fn the_delegates_are_read_from_the_identity_as_node_ids() {
        let identity = json!({"delegates": ["did:key:z6Mka", "did:key:z6Mkb"], "threshold": 1});
        assert_eq!(parse_delegates(&identity), ["z6Mka", "z6Mkb"]);
        assert!(parse_delegates(&json!({})).is_empty());
    }

    #[test]
    fn an_error_of_several_lines_stays_on_its_jobs_line() {
        let check = crate::run::tests::job("check");
        let outcomes = [(&check, Ended::at_once(Outcome::Error("a\n\nb".into())))];
        assert_eq!(
            report_under("h", &outcomes),
            "h\n\n- ⚠️ check (quality:build): a  b"
        );
    }

    #[test]
    fn the_report_says_the_attempts_a_job_took() {
        let check = Job {
            name: "check".into(),
            job: "quality:build".into(),
            command: vec!["true".into()],
            ttl_secs: None,
            retry: Default::default(),
        };
        let second = Ended {
            attempt: 2,
            ..Ended::at_once(Outcome::Passed)
        };
        let third = Ended {
            attempt: 3,
            ..Ended::at_once(Outcome::Interrupted)
        };
        assert_eq!(
            report_under(
                &report_header("3a19cfd60289b3e8"),
                &[(&check, second), (&check, third)]
            ),
            "ferris ci · `3a19cfd`\n\n- ✅ check (quality:build): passed on the second attempt\n- ⚠️ check (quality:build): 3 attempts interrupted"
        );
    }

    #[test]
    fn a_log_with_backticks_cannot_close_the_block_that_quotes_it() {
        let build = Job {
            name: "build".into(),
            job: "quality:build".into(),
            command: vec!["true".into()],
            ttl_secs: None,
            retry: Default::default(),
        };
        let log = "error:\n```rust\nfn main() {}\n```\nafter";
        let outcomes = [(
            &build,
            Outcome::Failed {
                exit_code: Some(1),
                reason: None,
                log_tail: log.into(),
            },
        )];
        let outcomes = outcomes.map(|(job, outcome)| (job, Ended::at_once(outcome)));
        let report = report_under(&report_header("3a19cfd60289b3e8"), &outcomes);
        let quoted = report.split_once("build:\n").unwrap().1;
        assert_eq!(quoted, format!("````\n{log}\n````"));
    }
}
