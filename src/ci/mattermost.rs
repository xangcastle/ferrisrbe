//! Live CI in Mattermost: the post of a patch ([`crate::board`]) is created
//! when a revision's runs start and edited as each run moves (queued,
//! warming, running, done); a failed job gets a reply in its thread with the
//! end of its log. The bot, its token and the channel come from
//! `MATTERMOST_*`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tracing::warn;

use crate::board::{self, Board, JobRow, RevisionRow};
use crate::config::MattermostSettings;
use crate::run::{Ended, ATTEMPTS};
use crate::sandbox::{Outcome, Progress};

/// How long changes gather before the post is edited, so a burst of state
/// changes costs one request.
const DEBOUNCE: Duration = Duration::from_secs(1);

/// The longest detail shown for an error, which can quote a whole response.
const MAX_DETAIL: usize = 160;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// The Mattermost REST API, as the CI bot, and the posts its revisions
/// are editing.
pub struct Mattermost {
    http: reqwest::Client,
    settings: MattermostSettings,
    live: Mutex<HashMap<String, Weak<Shared>>>,
    opening: tokio::sync::Mutex<()>,
}

/// The post of a patch as every revision running on it shares it: one
/// board, and edits sent one at a time, each with the board as it is when
/// it goes out, so a slower edit never brings back an older board.
struct Shared {
    id: String,
    board: Mutex<Board>,
    sending: tokio::sync::Mutex<()>,
}

impl Mattermost {
    pub fn new(settings: MattermostSettings) -> anyhow::Result<Self> {
        Ok(Self {
            http: rbe_tls_roots::http_client_builder()
                .timeout(Duration::from_secs(30))
                .build()?,
            settings,
            live: Mutex::new(HashMap::new()),
            opening: tokio::sync::Mutex::new(()),
        })
    }

    /// Edits the post to its board as it is now, after any edit in flight.
    async fn send(&self, shared: &Shared) -> anyhow::Result<()> {
        let _turn = shared.sending.lock().await;
        let (message, props) = snapshot(&shared.board);
        self.patch(&shared.id, &message, props).await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> anyhow::Result<Value> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.settings.base))
            .bearer_auth(&self.settings.token);
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&body)?);
        }
        let response = request.send().await?;
        let status = response.status();
        let text = response.text().await?;
        anyhow::ensure!(
            status.is_success(),
            "{path}: {status} {}",
            text.chars().take(200).collect::<String>()
        );
        Ok(if status == StatusCode::NO_CONTENT || text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)?
        })
    }

    async fn create(
        &self,
        message: &str,
        props: Value,
        root: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut body = json!({
            "channel_id": self.settings.channel,
            "message": message,
            "props": props,
        });
        if let Some(root) = root {
            body["root_id"] = json!(root);
        }
        let post = self.request(Method::POST, "/posts", Some(body)).await?;
        post["id"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("POST /posts answered no id"))
    }

    async fn patch(&self, id: &str, message: &str, props: Value) -> anyhow::Result<()> {
        self.request(
            Method::PUT,
            &format!("/posts/{id}/patch"),
            Some(json!({"message": message, "props": props})),
        )
        .await
        .map(|_| ())
    }

    /// The oldest post of the channel that carries `group` and its board:
    /// the one a ferris-ci that restarted had been editing.
    async fn find(&self, hashtag: &str, group: &str) -> anyhow::Result<Option<(String, Board)>> {
        let channel = self
            .request(
                Method::GET,
                &format!("/channels/{}", self.settings.channel),
                None,
            )
            .await?;
        let team = channel["team_id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("the channel has no team"))?;
        let found = self
            .request(
                Method::POST,
                &format!("/teams/{team}/posts/search"),
                Some(json!({"terms": hashtag, "is_or_search": false})),
            )
            .await?;
        Ok(found["posts"]
            .as_object()
            .into_iter()
            .flat_map(|posts| posts.values())
            .filter(|post| post["channel_id"] == self.settings.channel.as_str())
            .filter_map(|post| {
                let board: Board =
                    serde_json::from_value(post["props"][board::PROPS_KEY].clone()).ok()?;
                (board.group == group).then(|| {
                    (
                        post["create_at"].as_i64().unwrap_or(0),
                        post["id"].as_str().unwrap_or_default().to_string(),
                        board,
                    )
                })
            })
            .min_by_key(|(created, id, _)| (*created, id.clone()))
            .map(|(_, id, board)| (id, board)))
    }
}

/// The post of a patch while one of its revisions runs.
pub struct Post {
    mattermost: Arc<Mattermost>,
    shared: Arc<Shared>,
    revision: String,
    dirty: Arc<Notify>,
    stop: Arc<Notify>,
    updater: tokio::task::JoinHandle<()>,
}

impl Post {
    /// Finds the patch's post, or creates it, with `revision` and its jobs
    /// queued, and starts editing it as they move. A revision that starts
    /// while another runs on the same patch joins its board.
    pub async fn open(
        mattermost: Arc<Mattermost>,
        board: Board,
        revision: &str,
        head: &str,
        jobs: &[(String, String)],
    ) -> anyhow::Result<Self> {
        let opening = mattermost.opening.lock().await;
        let live = mattermost
            .live
            .lock()
            .expect("live lock")
            .get(&board.group)
            .and_then(Weak::upgrade);
        let shared = match live {
            Some(shared) => {
                queue(
                    &mut shared.board.lock().expect("board lock"),
                    revision,
                    head,
                    jobs,
                );
                mattermost.send(&shared).await?;
                shared
            }
            None => {
                let shared = Arc::new(start(&mattermost, board, revision, head, jobs).await?);
                let mut live = mattermost.live.lock().expect("live lock");
                live.retain(|_, post| post.strong_count() > 0);
                let group = shared.board.lock().expect("board lock").group.clone();
                live.insert(group, Arc::downgrade(&shared));
                shared
            }
        };
        drop(opening);
        let dirty = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());
        let updater = tokio::spawn({
            let (mattermost, shared, dirty, stop) = (
                mattermost.clone(),
                shared.clone(),
                dirty.clone(),
                stop.clone(),
            );
            async move {
                loop {
                    tokio::select! {
                        _ = dirty.notified() => {}
                        _ = stop.notified() => return,
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(DEBOUNCE) => {}
                        _ = stop.notified() => return,
                    }
                    if let Err(e) = mattermost.send(&shared).await {
                        warn!("editing the post {}: {e:#}", shared.id);
                    }
                }
            }
        });
        Ok(Self {
            mattermost,
            shared,
            revision: revision.to_string(),
            dirty,
            stop,
            updater,
        })
    }

    fn update(&self, name: &str, change: impl FnOnce(&mut JobRow)) {
        let mut board = self.shared.board.lock().expect("board lock");
        if let Some(job) = board
            .revisions
            .get_mut(&self.revision)
            .and_then(|revision| revision.jobs.get_mut(name))
        {
            change(job);
            job.updated_ms = now_ms();
        }
        drop(board);
        self.dirty.notify_one();
    }

    /// Shows where the run of job `name` is.
    pub fn progress(&self, name: &str, progress: &Progress) {
        self.update(name, |job| {
            if !progress.sandbox.is_empty() {
                job.sandbox = progress.sandbox.to_string();
            }
            job.detail = match progress.state {
                "pending" => match progress.reason {
                    Some(reason) => format!("queued: {reason}"),
                    None => "queued".into(),
                },
                "warming" => "warming".into(),
                "retrying" => format!(
                    "retrying ({}/{ATTEMPTS}): {}",
                    progress.attempt,
                    progress.reason.unwrap_or_default()
                ),
                "ready" => match progress.node {
                    Some(node) => format!("running on `{node}`"),
                    None => "running".into(),
                },
                other => other.to_string(),
            };
        });
    }

    /// Shows how every job ended, edits the post a last time and replies
    /// in its thread for each failed job.
    pub async fn finish(self, head: &str, outcomes: &[(String, String, Ended)]) {
        for (name, _, ended) in outcomes {
            self.update(name, |job| {
                job.status = match ended.outcome {
                    Outcome::Passed => "passed",
                    Outcome::Failed { .. } => "failed",
                    Outcome::Error(_) | Outcome::Interrupted => "warning",
                }
                .into();
                job.detail = ended.detail().chars().take(MAX_DETAIL).collect();
            });
        }
        self.stop.notify_one();
        let _ = self.updater.await;
        if let Err(e) = self.mattermost.send(&self.shared).await {
            warn!("editing the post {}: {e:#}", self.shared.id);
        }
        for (name, job, ended) in outcomes {
            if let Outcome::Failed { log_tail, .. } = &ended.outcome {
                let reply = board::failure_reply(name, job, head, &ended.detail(), log_tail);
                if let Err(e) = self
                    .mattermost
                    .create(&reply, json!({}), Some(&self.shared.id))
                    .await
                {
                    warn!("replying on the post {}: {e:#}", self.shared.id);
                }
            }
        }
    }
}

/// The patch's post found or created with `revision` queued on `board`,
/// which takes the revisions the post already shows.
async fn start(
    mattermost: &Mattermost,
    mut board: Board,
    revision: &str,
    head: &str,
    jobs: &[(String, String)],
) -> anyhow::Result<Shared> {
    let tag = board::hashtag(&board.rid, &board.patch);
    let existing = mattermost
        .find(&tag, &board.group)
        .await
        .unwrap_or_else(|e| {
            warn!("looking for the post {tag}: {e:#}");
            None
        });
    if let Some((_, earlier)) = &existing {
        board.revisions = earlier.revisions.clone();
    }
    queue(&mut board, revision, head, jobs);
    let message = board::render(&board);
    let props = json!({ board::PROPS_KEY: board });
    let id = match existing {
        Some((id, _)) => {
            mattermost.patch(&id, &message, props).await?;
            id
        }
        None => mattermost.create(&message, props, None).await?,
    };
    Ok(Shared {
        id,
        board: Mutex::new(board),
        sending: tokio::sync::Mutex::new(()),
    })
}

/// Adds `revision` to `board`, or finds it there, with `jobs` queued and its
/// other jobs as they were.
fn queue(board: &mut Board, revision: &str, head: &str, jobs: &[(String, String)]) {
    let started = now_ms();
    let row = board
        .revisions
        .entry(revision.to_string())
        .or_insert_with(|| RevisionRow {
            seen_ms: started,
            ..Default::default()
        });
    row.head = head.to_string();
    for (name, job) in jobs {
        row.jobs.insert(
            name.clone(),
            JobRow {
                job: job.clone(),
                status: "running".into(),
                detail: "queued".into(),
                started_ms: started,
                updated_ms: started,
                sandbox: String::new(),
            },
        );
    }
}

fn snapshot(board: &Mutex<Board>) -> (String, Value) {
    let board = board.lock().expect("board lock");
    (board::render(&board), json!({ board::PROPS_KEY: *board }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, State};
    use axum::routing::{get, post, put};
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A Mattermost that keeps the boards its post was edited to, in the
    /// order it applied them; with `slow_progress`, an edit where no job
    /// has ended takes a while to apply, even after its client gave up.
    #[derive(Default)]
    struct Chat {
        posts: AtomicUsize,
        applied: Mutex<Vec<Board>>,
        slow_progress: bool,
    }

    async fn serve(chat: Arc<Chat>) -> Arc<Mattermost> {
        async fn channel() -> Json<Value> {
            Json(json!({"team_id": "team"}))
        }
        async fn search() -> Json<Value> {
            Json(json!({"posts": {}}))
        }
        async fn create(State(chat): State<Arc<Chat>>, Json(body): Json<Value>) -> Json<Value> {
            if body["root_id"].is_null() {
                chat.posts.fetch_add(1, Ordering::SeqCst);
            }
            Json(json!({"id": "post-1"}))
        }
        async fn patch(
            State(chat): State<Arc<Chat>>,
            Path(_id): Path<String>,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            let board: Board =
                serde_json::from_value(body["props"][board::PROPS_KEY].clone()).unwrap();
            let mut jobs = board
                .revisions
                .values()
                .flat_map(|revision| revision.jobs.values());
            let progress_only = jobs.all(|job| job.status == "running");
            let delay = if chat.slow_progress && progress_only {
                Duration::from_millis(400)
            } else {
                Duration::ZERO
            };
            let applying = tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                chat.applied.lock().unwrap().push(board);
            });
            let _ = applying.await;
            Json(json!({}))
        }
        let app = Router::new()
            .route("/channels/{id}", get(channel))
            .route("/teams/{team}/posts/search", post(search))
            .route("/posts", post(create))
            .route("/posts/{id}/patch", put(patch))
            .with_state(chat);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Arc::new(
            Mattermost::new(MattermostSettings {
                base: format!("http://{address}"),
                token: "token".into(),
                channel: "channel".into(),
            })
            .unwrap(),
        )
    }

    fn patch_board() -> Board {
        Board {
            group: board::group("rad:z1", "p1"),
            rid: "rad:z1".into(),
            patch: "p1".into(),
            ..Default::default()
        }
    }

    fn jobs() -> Vec<(String, String)> {
        vec![("build".to_string(), "quality:build".to_string())]
    }

    fn running() -> Progress<'static> {
        Progress {
            sandbox: "ferris-sandbox-1",
            state: "ready",
            reason: None,
            node: Some("node-a"),
            attempt: 1,
        }
    }

    fn passed() -> Vec<(String, String, Ended)> {
        let ended = Ended::at_once(Outcome::Passed);
        vec![("build".into(), "quality:build".into(), ended)]
    }

    fn status(board: &Board, revision: &str) -> String {
        board.revisions[revision].jobs["build"].status.clone()
    }

    #[tokio::test]
    async fn two_revisions_of_a_patch_share_its_post_and_both_stay_on_it() {
        let chat = Arc::new(Chat::default());
        let mattermost = serve(chat.clone()).await;
        let jobs = jobs();
        let (first, second) = tokio::join!(
            Post::open(mattermost.clone(), patch_board(), "r1", "h1", &jobs),
            Post::open(mattermost.clone(), patch_board(), "r2", "h2", &jobs),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        first.progress("build", &running());
        second.progress("build", &running());
        first.finish("h1", &passed()).await;
        second.finish("h2", &passed()).await;

        assert_eq!(chat.posts.load(Ordering::SeqCst), 1, "one post per patch");
        let applied = chat.applied.lock().unwrap();
        let last = applied.last().unwrap();
        assert_eq!(status(last, "r1"), "passed");
        assert_eq!(status(last, "r2"), "passed");
    }

    #[test]
    fn the_jobs_a_retry_does_not_run_stay_as_they_were() {
        let mut board = patch_board();
        let both = [
            ("build".to_string(), "quality:build".to_string()),
            ("test".to_string(), "quality:test".to_string()),
        ];
        queue(&mut board, "r1", "h1", &both);
        let row = board.revisions.get_mut("r1").unwrap();
        assert!(row.seen_ms > 0);
        row.seen_ms = 7;
        for job in row.jobs.values_mut() {
            job.status = "failed".into();
        }
        queue(&mut board, "r1", "h1", &both[..1]);
        let row = &board.revisions["r1"];
        assert_eq!(row.jobs["build"].status, "running");
        assert_eq!(row.jobs["test"].status, "failed");
        assert_eq!(row.seen_ms, 7, "its place among the revisions");
    }

    #[tokio::test]
    async fn the_post_says_a_job_starts_again_and_then_where_it_is() {
        let chat = Arc::new(Chat::default());
        let mattermost = serve(chat.clone()).await;
        let post = Post::open(mattermost, patch_board(), "r1", "h1", &jobs())
            .await
            .unwrap();
        let detail = |post: &Post| {
            let board = post.shared.board.lock().unwrap();
            let job = &board.revisions["r1"].jobs["build"];
            (job.detail.clone(), job.sandbox.clone())
        };
        post.progress("build", &running());
        post.progress(
            "build",
            &Progress {
                sandbox: "",
                state: "retrying",
                reason: Some("evicted from `node-a`"),
                node: Some("node-a"),
                attempt: 2,
            },
        );
        assert_eq!(
            detail(&post),
            (
                "retrying (2/3): evicted from `node-a`".into(),
                "ferris-sandbox-1".into()
            )
        );
        post.progress(
            "build",
            &Progress {
                sandbox: "ferris-sandbox-2",
                state: "pending",
                reason: None,
                node: None,
                attempt: 2,
            },
        );
        assert_eq!(detail(&post), ("queued".into(), "ferris-sandbox-2".into()));
        let second = Ended {
            attempt: 2,
            ..Ended::at_once(Outcome::Passed)
        };
        post.finish("h1", &[("build".into(), "quality:build".into(), second)])
            .await;
        let applied = chat.applied.lock().unwrap();
        let job = &applied.last().unwrap().revisions["r1"].jobs["build"];
        assert_eq!(job.detail, "passed on the second attempt");
    }

    #[tokio::test]
    async fn a_revision_s_edit_in_flight_never_undoes_another_s_final_edit() {
        let chat = Arc::new(Chat {
            slow_progress: true,
            ..Default::default()
        });
        let mattermost = serve(chat.clone()).await;
        let jobs = jobs();
        let first = Post::open(mattermost.clone(), patch_board(), "r1", "h1", &jobs)
            .await
            .unwrap();
        let second = Post::open(mattermost, patch_board(), "r2", "h2", &jobs)
            .await
            .unwrap();
        first.progress("build", &running());
        tokio::time::sleep(DEBOUNCE + Duration::from_millis(100)).await;
        second.finish("h2", &passed()).await;
        tokio::time::sleep(Duration::from_millis(600)).await;

        assert_eq!(
            status(chat.applied.lock().unwrap().last().unwrap(), "r2"),
            "passed"
        );
        first.finish("h1", &passed()).await;
    }

    #[tokio::test]
    async fn an_edit_in_flight_never_lands_after_the_final_one() {
        let chat = Arc::new(Chat {
            slow_progress: true,
            ..Default::default()
        });
        let mattermost = serve(chat.clone()).await;
        let post = Post::open(mattermost, patch_board(), "r1", "h1", &jobs())
            .await
            .unwrap();
        post.progress("build", &running());
        tokio::time::sleep(DEBOUNCE + Duration::from_millis(100)).await;
        post.finish("h1", &passed()).await;
        tokio::time::sleep(Duration::from_millis(600)).await;

        let applied = chat.applied.lock().unwrap();
        assert_eq!(status(applied.last().unwrap(), "r1"), "passed");
    }
}
