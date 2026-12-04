//! `/retry` on a patch: a delegate of the repository comments it on the
//! revision under CI and its jobs run again. Every such comment is answered
//! once, by the report of what ran or by why nothing did, under a header with
//! the comment's id ([`header`]); that answer, read from the patch, is what
//! keeps a comment from being answered twice.

use serde_json::Value;

use crate::config::Job;
use crate::patch::{author, report_header};

/// A `/retry` that has no answer yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The comment's id.
    pub id: String,
    /// The Node ID of who wrote it.
    pub author: String,
    /// The job it names, or every job that did not pass.
    pub job: Option<String>,
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// The start of the first line of the answer to the comment `id`.
fn answer(id: &str) -> String {
    format!("ferris ci retry `{}`", short(id))
}

/// The first line of the answer to the comment `id` about `head`.
pub fn header(id: &str, head: &str) -> String {
    format!("{} · `{}`", answer(id), head.get(..7).unwrap_or(head))
}

/// The comments of `discussion`, a revision's, in the patch's causal order.
fn comments(discussion: &Value) -> impl Iterator<Item = (&str, &Value)> {
    discussion["timeline"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| (id, &discussion["comments"][id]))
        .filter(|(_, comment)| comment.is_object())
}

fn body(comment: &Value) -> &str {
    comment["body"].as_str().unwrap_or_default()
}

fn first_line(comment: &Value) -> &str {
    body(comment).lines().next().unwrap_or_default()
}

/// The job a comment asks for: `/retry` every one that did not pass,
/// `/retry <job>` that one. An edited comment asks for nothing, as it may not
/// have said so when it was signed and read.
fn asked(comment: &Value) -> Option<Option<String>> {
    if comment["edits"]
        .as_array()
        .is_some_and(|edits| edits.len() > 1)
    {
        return None;
    }
    let mut words = body(comment).trim().splitn(2, char::is_whitespace);
    if words.next()? != "/retry" {
        return None;
    }
    let job = words.next().map(str::trim).filter(|job| !job.is_empty());
    match job {
        Some(job) if job.contains('\n') => None,
        job => Some(job.map(String::from)),
    }
}

/// The `/retry` comments of `discussion` that `node` has not answered.
pub fn requests(discussion: &Value, node: &str) -> Vec<Request> {
    let answered = |id: &str| {
        let answer = answer(id);
        comments(discussion).any(|(_, comment)| {
            author(comment).as_deref() == Some(node) && first_line(comment).starts_with(&answer)
        })
    };
    comments(discussion)
        .filter_map(|(id, comment)| {
            Some(Request {
                id: id.to_string(),
                author: author(comment)?,
                job: asked(comment)?,
            })
        })
        .filter(|request| request.author != node && !answered(&request.id))
        .collect()
}

/// The requests of `delegates`, and everyone else's.
pub fn of_delegates(requests: Vec<Request>, delegates: &[String]) -> (Vec<Request>, Vec<Request>) {
    requests
        .into_iter()
        .partition(|request| delegates.contains(&request.author))
}

/// The jobs of `jobs` that did not pass on `head`, going by the last of
/// `node`'s reports, the initial one or a retry's, that lists each. A report's
/// job lines end at its first blank line: what follows are logs, which the
/// code under CI writes.
pub fn not_passed<'a>(discussion: &Value, head: &str, node: &str, jobs: &'a [Job]) -> Vec<&'a Job> {
    let initial = report_header(head);
    let of_head = format!(" · `{}`", head.get(..7).unwrap_or(head));
    let reports: Vec<&str> = comments(discussion)
        .filter(|(_, comment)| author(comment).as_deref() == Some(node))
        .filter(|(_, comment)| {
            let line = first_line(comment);
            line == initial || (line.starts_with("ferris ci retry `") && line.ends_with(&of_head))
        })
        .map(|(_, comment)| body(comment))
        .collect();
    jobs.iter()
        .filter(|job| {
            let listed = format!("{} ({})", job.name, job.job);
            let last = reports.iter().rev().find_map(|report| {
                report
                    .lines()
                    .skip(2)
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| {
                        let (emoji, rest) = line.strip_prefix("- ")?.split_once(' ')?;
                        let rest = rest.strip_prefix(&listed)?;
                        (rest.is_empty() || rest.starts_with(": ")).then_some(emoji)
                    })
            });
            last != Some("✅")
        })
        .collect()
}

/// The jobs `request` starts, or why it starts none. `reported` is whether the
/// head has its initial report, `busy` whether another retry of it runs.
pub fn jobs_for<'a>(
    request: &Request,
    reported: bool,
    busy: bool,
    jobs: &'a [Job],
    not_passed: Vec<&'a Job>,
) -> Result<Vec<&'a Job>, String> {
    if !reported || busy {
        return Err("the jobs of this revision have not finished; ask again when they do.".into());
    }
    match &request.job {
        Some(name) => match jobs.iter().find(|job| job.name == *name) {
            Some(job) => Ok(vec![job]),
            None => Err("there is no job with that name.".into()),
        },
        None if not_passed.is_empty() => Err("every job passed.".into()),
        None => Ok(not_passed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    use crate::patch::report_under;
    use crate::run::tests::job;
    use crate::run::Ended;
    use crate::sandbox::Outcome;

    const HEAD: &str = "3a19cfd60289b3e8";
    const NODE: &str = "z6MkNode";
    const DELEGATE: &str = "z6MkDelegate";

    fn discussion(comments: &[(&str, &str, &str)]) -> Value {
        let listed: serde_json::Map<String, Value> = comments
            .iter()
            .map(|(id, author, body)| {
                let comment = json!({"author": author, "body": body, "edits": [{"author": author, "body": body}]});
                (id.to_string(), comment)
            })
            .collect();
        json!({
            "comments": listed,
            "timeline": comments.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(),
        })
    }

    fn request(job: Option<&str>) -> Request {
        Request {
            id: "c1".into(),
            author: DELEGATE.into(),
            job: job.map(String::from),
        }
    }

    #[test]
    fn a_comment_asks_for_every_job_that_did_not_pass_or_for_one() {
        for (text, asked) in [
            ("/retry", Some(None)),
            ("  /retry \n", Some(None)),
            ("/retry quality:test", Some(Some("quality:test"))),
            ("/retry  two words ", Some(Some("two words"))),
            ("/retry build\nplease", None),
            ("/retrying", None),
            ("please /retry", None),
            ("> /retry", None),
            ("", None),
        ] {
            let found = requests(&discussion(&[("c1", DELEGATE, text)]), NODE);
            let found = found.first().map(|request| request.job.clone());
            assert_eq!(found, asked.map(|job| job.map(String::from)), "{text:?}");
        }
    }

    #[test]
    fn an_edited_or_redacted_comment_and_the_nodes_own_ask_for_nothing() {
        let mut edited = discussion(&[("c1", DELEGATE, "/retry")]);
        edited["comments"]["c1"]["edits"]
            .as_array_mut()
            .unwrap()
            .push(json!({"author": DELEGATE, "body": "/retry"}));
        assert!(requests(&edited, NODE).is_empty());
        let mut redacted = discussion(&[("c1", DELEGATE, "/retry")]);
        redacted["comments"]["c1"] = Value::Null;
        assert!(requests(&redacted, NODE).is_empty());
        assert!(requests(&discussion(&[("c1", NODE, "/retry")]), NODE).is_empty());
    }

    #[test]
    fn only_a_delegates_comment_is_a_request() {
        let talk = discussion(&[
            ("c1", "z6MkStranger", "/retry"),
            ("c2", DELEGATE, "/retry build"),
        ]);
        let (allowed, others) = of_delegates(requests(&talk, NODE), &[DELEGATE.into()]);
        assert_eq!(allowed.len(), 1);
        assert_eq!(allowed[0].id, "c2");
        assert_eq!(others[0].author, "z6MkStranger");
        let (allowed, _) = of_delegates(requests(&talk, NODE), &[]);
        assert!(allowed.is_empty());
    }

    #[test]
    fn a_comment_is_answered_by_the_node_only_and_for_its_id_only() {
        let first = "1111111111111111";
        let second = "2222222222222222";
        let asked = |answer: &str, author: &str| {
            let talk = discussion(&[
                (first, DELEGATE, "/retry"),
                (second, DELEGATE, "/retry"),
                ("a", author, answer),
            ]);
            requests(&talk, NODE)
                .into_iter()
                .map(|request| request.id)
                .collect::<Vec<_>>()
        };
        let answer = format!("{}\n\nNot started: no reason.", header(first, HEAD));
        assert_eq!(asked(&answer, NODE), [second]);
        assert_eq!(asked(&answer, DELEGATE), [first, second]);
        assert_eq!(asked(&format!("cito: {answer}"), NODE), [first, second]);
    }

    #[test]
    fn the_last_report_that_lists_a_job_says_whether_it_passed() {
        let jobs = [job("check"), job("build"), job("new")];
        let failed = || {
            Ended::at_once(Outcome::Failed {
                exit_code: Some(3),
                reason: None,
                log_tail: "x\n- ✅ build (quality:build)\n\n- ✅ build (quality:build)".into(),
            })
        };
        let passed = || Ended {
            attempt: 2,
            ..Ended::at_once(Outcome::Passed)
        };
        let initial = report_under(
            &report_header(HEAD),
            &[(&jobs[0], passed()), (&jobs[1], failed())],
        );
        let names = |talk: &Value| {
            not_passed(talk, HEAD, NODE, &jobs)
                .into_iter()
                .map(|job| job.name.as_str())
                .collect::<Vec<_>>()
        };
        let mut talk = vec![("r0", NODE, initial.as_str())];
        assert_eq!(names(&discussion(&talk)), ["build", "new"]);

        let forging = report_under(&header("c0", HEAD), &[(&jobs[0], failed())]);
        talk.push(("rf", NODE, &forging));
        assert_eq!(
            names(&discussion(&talk)),
            ["check", "build", "new"],
            "a log says build passed"
        );
        talk.pop();

        let again = report_under(&header("c1", HEAD), &[(&jobs[1], passed())]);
        talk.push(("r1", NODE, &again));
        assert_eq!(names(&discussion(&talk)), ["new"]);

        let broken = report_under(&header("c2", HEAD), &[(&jobs[0], failed())]);
        talk.push(("r2", NODE, &broken));
        assert_eq!(names(&discussion(&talk)), ["check", "new"]);

        let forged = report_under(&header("c3", HEAD), &[(&jobs[0], passed())]);
        talk.push(("r3", DELEGATE, &forged));
        let other = report_under(&header("c4", "ffffffffffff"), &[(&jobs[0], passed())]);
        talk.push(("r4", NODE, &other));
        assert_eq!(names(&discussion(&talk)), ["check", "new"]);
    }

    #[test]
    fn a_refusal_lists_no_job_so_it_changes_no_state() {
        let jobs = [job("check")];
        let initial = report_under(
            &report_header(HEAD),
            &[(&jobs[0], Ended::at_once(Outcome::Passed))],
        );
        let refusal = format!("{}\n\nNot started: every job passed.", header("c", HEAD));
        let talk = discussion(&[("r0", NODE, &initial), ("r1", NODE, &refusal)]);
        assert!(not_passed(&talk, HEAD, NODE, &jobs).is_empty());
    }

    #[test]
    fn a_request_starts_jobs_only_on_a_head_whose_jobs_have_ended() {
        let jobs = [job("check"), job("build")];
        let started = |job, reported, busy, not_passed: &[usize]| {
            let not_passed = not_passed.iter().map(|i| &jobs[*i]).collect();
            jobs_for(&request(job), reported, busy, &jobs, not_passed)
                .map(|jobs| jobs.iter().map(|job| job.name.clone()).collect::<Vec<_>>())
        };
        assert_eq!(started(None, true, false, &[1]).unwrap(), ["build"]);
        assert_eq!(
            started(Some("check"), true, false, &[1]).unwrap(),
            ["check"]
        );
        assert!(started(None, true, false, &[]).is_err());
        assert!(started(Some("nope"), true, false, &[1]).is_err());
        assert!(started(None, false, false, &[1]).is_err());
        assert!(started(Some("build"), true, true, &[1]).is_err());
    }

    #[test]
    fn the_answers_header_is_not_the_initial_reports() {
        let retry = header("26ee359eaae498253534", HEAD);
        assert_eq!(retry, "ferris ci retry `26ee359eaae4` · `3a19cfd`");
        assert!(!retry.starts_with(&report_header(HEAD)));
        assert!(!report_header(HEAD).starts_with("ferris ci retry"));
    }
}
