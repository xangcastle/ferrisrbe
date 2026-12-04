//! The Mattermost post of a patch: one post per patch that ferris-ci edits as
//! its runs progress, a section per revision (newest first, a job table
//! with the same emojis and columns) and a hashtag that finds the post again
//! after a restart. The whole state travels in the post's props.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The props key holding [`Board`], next to the merge requests' `cosmos_ci`.
pub const PROPS_KEY: &str = "ferris_ci";

/// Mattermost refuses longer posts; older revisions shrink to fit.
const MAX_MESSAGE_LEN: usize = 16000;

/// Revisions shown with their job table; older ones get one line each.
const FULL_REVISIONS: usize = 4;

/// Everything the post shows about one patch.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Board {
    /// `patch:<rid>:<patch id>`, what the post is found by.
    pub group: String,
    pub rid: String,
    pub repo: String,
    pub patch: String,
    pub title: String,
    pub author: String,
    pub revisions: BTreeMap<String, RevisionRow>,
}

/// One revision of the patch and its jobs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RevisionRow {
    pub head: String,
    /// When ferris-ci first saw it, to order revisions newest first.
    pub seen_ms: u64,
    pub jobs: BTreeMap<String, JobRow>,
}

/// One job of a revision, as its run goes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobRow {
    /// The CI job whose warm image the run starts from.
    pub job: String,
    /// `running`, `passed`, `failed` or `warning`, the merge requests' words.
    pub status: String,
    pub detail: String,
    pub started_ms: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub sandbox: String,
}

impl JobRow {
    pub fn is_final(&self) -> bool {
        matches!(self.status.as_str(), "passed" | "failed" | "warning")
    }
}

/// `patch:<rid>:<patch id>`.
pub fn group(rid: &str, patch: &str) -> String {
    format!("patch:{rid}:{patch}")
}

/// `#ciradicle<rid><patch>`: one alphanumeric token, so Mattermost's
/// full-text search matches it exactly, as `#cimr<iid>` does.
pub fn hashtag(rid: &str, patch: &str) -> String {
    let alnum = |text: &str| -> String {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_lowercase()
    };
    let short = |text: &str, n: usize| text.chars().take(n).collect::<String>();
    format!(
        "#ciradicle{}{}",
        alnum(&short(rid.trim_start_matches("rad:"), 12)),
        alnum(&short(patch, 12))
    )
}

fn emoji(status: &str) -> &'static str {
    match status {
        "running" => "🟡",
        "warning" => "⚠️",
        "passed" => "✅",
        "failed" => "❌",
        _ => "❓",
    }
}

fn short(text: &str) -> &str {
    text.get(..7).unwrap_or(text)
}

/// Text from a patch or a run, shown as written but unable to mention
/// anyone: a zero-width space after each `@` splits `@channel` in two words
/// for Mattermost's mention parser.
fn inert(text: &str) -> String {
    text.replace('@', "@\u{200B}")
}

fn cell(text: &str) -> String {
    inert(text).replace('|', "\\|").replace('\n', " ")
}

/// A backtick fence longer than any run of backticks in `code`, so no line
/// of it can close the block early: Mattermost closes a fenced block only
/// with a line that starts with the whole opening fence.
pub(crate) fn fence(code: &str) -> String {
    let longest = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

/// `45s`, `3m07s`: the merge requests' format.
pub fn elapsed(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    }
}

/// The status of a revision from its jobs, as `overall_status` decides it.
pub fn overall(revision: &RevisionRow) -> &'static str {
    let jobs: Vec<&JobRow> = revision.jobs.values().collect();
    if jobs.iter().any(|job| job.status == "failed") {
        "failed"
    } else if jobs.is_empty() || jobs.iter().any(|job| !job.is_final()) {
        "running"
    } else if jobs.iter().any(|job| job.status == "warning") {
        "warning"
    } else {
        "passed"
    }
}

fn newest_first(board: &Board) -> Vec<(&String, &RevisionRow)> {
    let mut revisions: Vec<_> = board.revisions.iter().collect();
    revisions.sort_by(|a, b| b.1.seen_ms.cmp(&a.1.seen_ms).then(b.0.cmp(a.0)));
    revisions
}

fn header(board: &Board) -> Vec<String> {
    let mut lines = vec![format!(
        "### 🌱 {} · patch `{}`",
        cell(&board.repo),
        short(&board.patch)
    )];
    if !board.title.is_empty() {
        lines.push(format!("**{}**", cell(&board.title)));
    }
    let author = board
        .author
        .trim_start_matches("did:key:")
        .get(..12)
        .unwrap_or(&board.author);
    lines.push(format!(
        "`{author}…` · `{}` · `rad patch checkout {}`",
        board.rid,
        short(&board.patch)
    ));
    lines
}

fn section(id: &str, revision: &RevisionRow) -> Vec<String> {
    let mut lines = vec![
        String::new(),
        format!(
            "#### {} Revision `{}` · `{}`",
            emoji(overall(revision)),
            short(id),
            short(&revision.head)
        ),
        String::new(),
        "| Job | Estado | Tiempo | Detalle |".to_string(),
        "|:--|:--|--:|:--|".to_string(),
    ];
    for (name, job) in &revision.jobs {
        lines.push(format!(
            "| {} ({}) | {} {} | {} | {} |",
            cell(name),
            cell(&job.job),
            emoji(&job.status),
            job.status,
            elapsed(job.updated_ms.saturating_sub(job.started_ms)),
            cell(&job.detail)
        ));
    }
    lines
}

fn one_line(id: &str, revision: &RevisionRow) -> String {
    format!(
        "- {} `{}` · `{}`",
        emoji(overall(revision)),
        short(id),
        short(&revision.head)
    )
}

/// The post's Markdown: the newest revisions with their tables, older ones
/// in one line, then the hashtag; shortened until it fits.
pub fn render(board: &Board) -> String {
    let revisions = newest_first(board);
    let tag = vec![String::new(), hashtag(&board.rid, &board.patch)];
    let mut message = String::new();
    for full in (0..=revisions.len().min(FULL_REVISIONS)).rev() {
        let mut lines = header(board);
        for (id, revision) in &revisions[..full] {
            lines.extend(section(id, revision));
        }
        let older: Vec<String> = revisions[full..]
            .iter()
            .map(|(id, revision)| one_line(id, revision))
            .collect();
        if !older.is_empty() {
            lines.push(String::new());
            lines.extend(older);
        }
        lines.extend(tag.clone());
        message = lines.join("\n");
        if message.len() <= MAX_MESSAGE_LEN {
            return message;
        }
    }
    message.chars().take(MAX_MESSAGE_LEN).collect()
}

/// The thread reply for a failed job: its exit and the end of its log.
pub fn failure_reply(name: &str, job: &str, head: &str, why: &str, log_tail: &str) -> String {
    let mut message = format!(
        "❌ **{}** ({}) en `{}`: {}",
        inert(name),
        inert(job),
        short(head),
        inert(why)
    );
    if !log_tail.trim().is_empty() {
        let log = log_tail.trim_end();
        let fence = fence(log);
        message.push_str(&format!("\n{fence}\n{log}\n{fence}"));
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(status: &str, detail: &str) -> JobRow {
        JobRow {
            job: "quality:build".into(),
            status: status.into(),
            detail: detail.into(),
            started_ms: 1_000,
            updated_ms: 66_000,
            sandbox: "ferris-sandbox-x".into(),
        }
    }

    fn board() -> Board {
        let mut board = Board {
            group: group("rad:z4B9yQ", "39172dec"),
            rid: "rad:z4B9yQ".into(),
            repo: "radicle-noise-e2e".into(),
            patch: "39172dec28a6".into(),
            title: "ci: test | with bar".into(),
            author: "did:key:z6MkupMu3yQKMwqbwn8Wud".into(),
            ..Default::default()
        };
        board.revisions.insert(
            "39172de0".into(),
            RevisionRow {
                head: "2962d248".into(),
                seen_ms: 1,
                jobs: [("checkout".to_string(), job("passed", ""))].into(),
            },
        );
        board.revisions.insert(
            "da79377e".into(),
            RevisionRow {
                head: "06ea42ed".into(),
                seen_ms: 2,
                jobs: [
                    ("checkout".to_string(), job("running", "warming")),
                    ("build".to_string(), job("failed", "exit 3")),
                ]
                .into(),
            },
        );
        board
    }

    #[test]
    fn the_post_shows_the_newest_revision_first_with_a_job_table() {
        let message = render(&board());
        let newest = message.find("Revision `da79377`").unwrap();
        let oldest = message.find("Revision `39172de`").unwrap();
        assert!(newest < oldest, "{message}");
        assert!(message.starts_with("### 🌱 radicle-noise-e2e · patch `39172de`"));
        assert!(message.contains("**ci: test \\| with bar**"));
        assert!(message.contains("#### ❌ Revision `da79377` · `06ea42e`"));
        assert!(message.contains("| checkout (quality:build) | 🟡 running | 1m05s | warming |"));
        assert!(message.contains("| build (quality:build) | ❌ failed | 1m05s | exit 3 |"));
        assert!(
            message.ends_with("\n#ciradiclez4b9yq39172dec28a6"),
            "{message}"
        );
    }

    #[test]
    fn older_revisions_shrink_to_one_line() {
        let mut board = board();
        for n in 0..6u64 {
            board.revisions.insert(
                format!("aaaa00{n}"),
                RevisionRow {
                    head: format!("bbbb00{n}"),
                    seen_ms: 10 + n,
                    jobs: [("checkout".to_string(), job("passed", ""))].into(),
                },
            );
        }
        let message = render(&board);
        assert_eq!(message.matches("#### ").count(), FULL_REVISIONS);
        assert!(message.contains("\n- ✅ `39172de` · `2962d24`"));
    }

    #[test]
    fn a_revision_is_running_until_every_job_is_final_and_failed_wins() {
        let row = |statuses: &[&str]| RevisionRow {
            jobs: statuses
                .iter()
                .enumerate()
                .map(|(i, status)| (i.to_string(), job(status, "")))
                .collect(),
            ..Default::default()
        };
        assert_eq!(overall(&row(&[])), "running");
        assert_eq!(overall(&row(&["passed", "running"])), "running");
        assert_eq!(overall(&row(&["failed", "running"])), "failed");
        assert_eq!(overall(&row(&["passed", "warning"])), "warning");
        assert_eq!(overall(&row(&["passed", "passed"])), "passed");
    }

    #[test]
    fn the_board_round_trips_through_the_post_props() {
        let board = board();
        let props = serde_json::to_value(&board).unwrap();
        assert_eq!(serde_json::from_value::<Board>(props).unwrap(), board);
    }

    #[test]
    fn text_from_the_patch_or_the_run_mentions_nobody() {
        let mut board = board();
        board.title = "@channel mira esto".into();
        board.repo = "@all".into();
        let revision = board.revisions.values_mut().next().unwrap();
        revision
            .jobs
            .insert("@here".into(), job("warning", "answer: tell @devs"));
        let message = render(&board);
        for mention in ["@channel", "@all", "@here", "@devs"] {
            assert!(!message.contains(mention), "{mention} reached the post");
        }
        assert!(message.contains("**@\u{200B}channel mira esto**"));

        let reply = failure_reply("@here", "build", "da79377", "aviso a @all", "");
        assert!(!reply.contains("@here") && !reply.contains("@all"));
    }

    #[test]
    fn a_log_with_backticks_cannot_close_the_block_that_quotes_it() {
        let log = "error:\n```\n@all salid\n`````rust";
        let reply = failure_reply("build", "build", "da79377", "exit 1", log);
        let lines: Vec<&str> = reply.lines().collect();
        assert_eq!(lines[1], "``````");
        assert_eq!(*lines.last().unwrap(), "``````");
        assert_eq!(lines[2..lines.len() - 1].join("\n"), log);
        let plain = failure_reply("build", "build", "da79377", "exit 1", "no backticks");
        assert!(plain.ends_with("\n```\nno backticks\n```"));
    }

    #[test]
    fn times_read_as_minutes_and_seconds() {
        assert_eq!(elapsed(45_000), "45s");
        assert_eq!(elapsed(187_000), "3m07s");
    }
}
