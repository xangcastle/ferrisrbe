//! Runs on FerrisRBE's sandbox API (`bazel/rbe/docs/sandboxes.md`).

use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use serde_json::Value;
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

use crate::config::{Config, Credentials};
use crate::run::ATTEMPT_WAITS;

const POLL: Duration = Duration::from_secs(5);
/// The first and the longest wait before asking again for a sandbox the API
/// refused because its quota was full.
const FULL_BACKOFF: (Duration, Duration) = (Duration::from_secs(10), Duration::from_secs(120));
/// The first and the longest wait before sending again a request the API
/// could not answer, and for how long it is sent again.
const OUTAGE_BACKOFF: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(15));
const OUTAGE: Duration = Duration::from_secs(120);
/// How long a sandbox may take to go away once it is stopping.
const STOPPING: Duration = Duration::from_secs(60);
/// The lines of a failed run's log the report quotes.
const LOG_TAIL_LINES: usize = 40;

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed {
        exit_code: Option<i32>,
        reason: Option<String>,
        log_tail: String,
    },
    /// The run could not start or finish: the API refused it, it timed out.
    Error(String),
    /// The cluster took its last attempt away.
    Interrupted,
}

/// What took an attempt of a run away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interruption {
    /// `evicted`, `node_lost`, or `lost`: gone without saying why.
    pub cause: String,
    /// Whether its command may have started.
    pub started: bool,
    pub node: Option<String>,
}

impl Interruption {
    /// What interrupted `sandbox`, which failed or is stopping, when its cause
    /// is one that another attempt may not meet.
    fn of(sandbox: &Value) -> Option<Self> {
        let cause = sandbox["cause"].as_str()?;
        matches!(cause, "evicted" | "node_lost").then(|| Self {
            cause: cause.into(),
            started: sandbox.get("started_at").is_none_or(|at| !at.is_null()),
            node: sandbox["node"].as_str().map(String::from),
        })
    }
}

impl std::fmt::Display for Interruption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.cause.as_str() {
            "evicted" => "evicted",
            "node_lost" => "lost with its node, gone",
            _ => "gone",
        };
        match &self.node {
            Some(node) => write!(f, "{what} from `{node}`"),
            None => f.write_str(what),
        }
    }
}

/// How an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub outcome: Outcome,
    /// What interrupted it, if something did.
    pub interruption: Option<Interruption>,
}

impl Ended {
    fn for_good(outcome: Outcome) -> Self {
        Self {
            outcome,
            interruption: None,
        }
    }

    fn interrupted(interruption: Interruption) -> Self {
        Self {
            outcome: Outcome::Interrupted,
            interruption: Some(interruption),
        }
    }

    /// How the attempt whose sandbox is gone, or does not finish going, ended:
    /// `last` is the last that was seen of it, and only what it said while
    /// stopping tells. One that says nothing may have run until it went.
    fn gone(last: &Value) -> Self {
        match last["cause"].as_str() {
            Some(cause) => match Interruption::of(last) {
                Some(interruption) => Self::interrupted(interruption),
                None => Self::for_good(Outcome::Error(cause.into())),
            },
            None => Self::interrupted(Interruption {
                cause: "lost".into(),
                started: true,
                node: last["node"].as_str().map(String::from),
            }),
        }
    }
}

/// How long a run may wait and how long it may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// From asking for its sandbox until its pod leaves `pending`: the API's
    /// full quota and the wait for a node.
    pub queue: Duration,
    /// From then until it ends.
    pub run: Duration,
}

/// How much longer than its run timeout a run's pod lives when its job sets no
/// TTL: Kubernetes counts the TTL from the node, image pull included.
pub const TTL_SLACK: Duration = Duration::from_secs(600);

/// Where a run is, each time the API reports a new state or reason.
#[derive(Debug, Clone, Copy)]
pub struct Progress<'a> {
    pub sandbox: &'a str,
    /// `pending`, `warming`, `ready` or `stopping`, or `retrying` between
    /// attempts.
    pub state: &'a str,
    /// Why it is still pending, when Kubernetes says, or what interrupted it.
    pub reason: Option<&'a str>,
    pub node: Option<&'a str>,
    /// Which attempt it is, or will be, counted from 1.
    pub attempt: u32,
}

/// FerrisRBE's sandbox API, with a Keycloak token when it needs one.
pub struct Client {
    http: reqwest::Client,
    api: String,
    credentials: Option<Credentials>,
    token: Mutex<Option<(String, Instant)>>,
    runs: Semaphore,
    full_backoff: (Duration, Duration),
    outage_backoff: (Duration, Duration),
    outage: Duration,
    stopping: Duration,
    poll: Duration,
    /// The waits before a run's second attempt and its third.
    pub attempt_waits: [Duration; 2],
}

/// The sending again of one request while the API cannot answer it.
struct Outage<'a> {
    client: &'a Client,
    since: Instant,
    wait: Duration,
}

impl Outage<'_> {
    /// Waits before another try, or gives `failure` back once the API has
    /// been unable to answer for too long.
    async fn wait(&mut self, failure: anyhow::Error) -> anyhow::Result<()> {
        if self.since.elapsed() + self.wait > self.client.outage {
            return Err(failure);
        }
        tracing::warn!("{failure:#}, trying again in {:?}", self.wait);
        tokio::time::sleep(self.wait).await;
        self.wait = (self.wait * 2).min(self.client.outage_backoff.1);
        Ok(())
    }
}

/// Whether a later try of a request answered with `status` may go better.
fn transient(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

impl Client {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            http: rbe_tls_roots::http_client_builder()
                .timeout(Duration::from_secs(60))
                .build()?,
            api: config.api.clone(),
            credentials: config.credentials.clone(),
            token: Mutex::new(None),
            runs: Semaphore::new(config.max_runs),
            full_backoff: FULL_BACKOFF,
            outage_backoff: OUTAGE_BACKOFF,
            outage: OUTAGE,
            stopping: STOPPING,
            poll: POLL,
            attempt_waits: ATTEMPT_WAITS,
        })
    }

    /// One of the runs the broker keeps at once.
    pub async fn permit(&self) -> SemaphorePermit<'_> {
        self.runs
            .acquire()
            .await
            .expect("the run semaphore is never closed")
    }

    /// Creates the sandbox of `request`, a run's attempt `number`, or follows `followed`, and waits for
    /// it to end within `timeouts`; a sandbox past one of them is deleted.
    pub async fn attempt(
        &self,
        request: &Value,
        number: u32,
        followed: Option<String>,
        timeouts: Timeouts,
        progress: &(dyn Fn(&Progress) + Send + Sync),
    ) -> anyhow::Result<Ended> {
        let queued_until = Instant::now() + timeouts.queue;
        let mut runs_until = None;
        let id = match followed {
            Some(id) => id,
            None => self.create(request, queued_until).await?,
        };
        let mut reported = None;
        let mut last = Value::Null;
        let mut stopping_since = None;
        loop {
            let (status, sandbox) = self.get(&format!("/api/sandboxes/{id}")).await?;
            if status == StatusCode::NOT_FOUND {
                return Ok(Ended::gone(&last));
            }
            anyhow::ensure!(status == StatusCode::OK, "GET sandbox {id}: {status}");
            let now = (
                sandbox["state"].as_str().unwrap_or_default().to_string(),
                sandbox["reason"].as_str().map(String::from),
            );
            if reported.as_ref() != Some(&now) {
                progress(&Progress {
                    sandbox: &id,
                    state: &now.0,
                    reason: now.1.as_deref(),
                    node: sandbox["node"].as_str(),
                    attempt: number,
                });
                reported = Some(now);
            }
            let pending = sandbox["state"] == "pending";
            let deadline = if pending {
                queued_until
            } else {
                *runs_until.get_or_insert_with(|| Instant::now() + timeouts.run)
            };
            match sandbox["state"].as_str() {
                Some("succeeded") => return Ok(Ended::for_good(Outcome::Passed)),
                Some("failed") => {
                    if let Some(interruption) = Interruption::of(&sandbox) {
                        return Ok(Ended::interrupted(interruption));
                    }
                    return Ok(Ended::for_good(Outcome::Failed {
                        exit_code: sandbox["exit_code"]
                            .as_i64()
                            .and_then(|c| i32::try_from(c).ok()),
                        reason: sandbox["reason"].as_str().map(String::from),
                        log_tail: self.log_tail(&id).await.unwrap_or_default(),
                    }));
                }
                Some("stopping") => {
                    let since = *stopping_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= self.stopping {
                        return Ok(Ended::gone(&sandbox));
                    }
                    tokio::time::sleep(self.poll).await;
                }
                _ if Instant::now() >= deadline => {
                    let _ = self
                        .call(Method::DELETE, &format!("/api/sandboxes/{id}"), None)
                        .await;
                    return Ok(Ended::for_good(Outcome::Error(if pending {
                        format!(
                            "waited {} s for a node: {}",
                            timeouts.queue.as_secs(),
                            sandbox["reason"].as_str().unwrap_or("pending")
                        )
                    } else {
                        format!("ran for more than {} s", timeouts.run.as_secs())
                    })));
                }
                _ => tokio::time::sleep(self.poll).await,
            }
            last = sandbox;
        }
    }

    /// The sandbox already started for `run_id`, by an earlier ferris-ci that
    /// restarted while it waited or by a creation whose answer was lost, while
    /// the API keeps it: a run stays a while after it ends, so its outcome is
    /// read instead of running it again. Of several, one that has not ended,
    /// then the one that expires last.
    pub async fn existing(&self, run_id: &str) -> anyhow::Result<Option<String>> {
        let (status, sandboxes) = self.get(&format!("/api/sandboxes?run_id={run_id}")).await?;
        anyhow::ensure!(
            status == StatusCode::OK,
            "GET sandboxes of {run_id}: {status}"
        );
        Ok(sandboxes
            .as_array()
            .into_iter()
            .flatten()
            .max_by_key(|sandbox| {
                let ended = matches!(
                    sandbox["state"].as_str(),
                    Some("stopping" | "succeeded" | "failed")
                );
                (
                    !ended,
                    sandbox["expires_at"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .and_then(|sandbox| sandbox["id"].as_str().map(String::from)))
    }

    /// Creates the sandbox of `request` and returns its id. A `429` means
    /// the quota is full and nothing was created, so it asks again, backing
    /// off, until `deadline`. Without an answer the sandbox may exist, so it
    /// is looked up before asking again.
    async fn create(&self, request: &Value, deadline: Instant) -> anyhow::Result<String> {
        let (mut wait, longest) = self.full_backoff;
        let mut outage = None;
        loop {
            let answer = self
                .call(Method::POST, "/api/sandboxes", Some(request))
                .await
                .and_then(|(status, body)| {
                    anyhow::ensure!(
                        !status.is_server_error(),
                        "POST /api/sandboxes: {status} {body}"
                    );
                    Ok((status, body))
                });
            let (status, created) = match answer {
                Ok(answer) => answer,
                Err(e) => {
                    outage.get_or_insert_with(|| self.outage()).wait(e).await?;
                    if let Some(run) = request["run_id"].as_str() {
                        if let Some(id) = self.existing(run).await? {
                            return Ok(id);
                        }
                    }
                    continue;
                }
            };
            outage = None;
            if status == StatusCode::TOO_MANY_REQUESTS && Instant::now() + wait < deadline {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(longest);
                continue;
            }
            anyhow::ensure!(
                status == StatusCode::CREATED,
                "POST /api/sandboxes: {status} {created}"
            );
            return created["id"]
                .as_str()
                .map(String::from)
                .ok_or_else(|| anyhow::anyhow!("POST /api/sandboxes answered no id"));
        }
    }

    async fn log_tail(&self, id: &str) -> anyhow::Result<String> {
        let response = self
            .send(
                self.http
                    .get(format!("{}/api/sandboxes/{id}/log", self.api)),
            )
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "GET log: {}",
            response.status()
        );
        Ok(tail(&response.text().await?, LOG_TAIL_LINES))
    }

    fn outage(&self) -> Outage<'_> {
        Outage {
            client: self,
            since: Instant::now(),
            wait: self.outage_backoff.0,
        }
    }

    /// `GET path`, sent again while the API cannot answer it.
    async fn get(&self, path: &str) -> anyhow::Result<(StatusCode, Value)> {
        let mut outage = self.outage();
        loop {
            match self.call(Method::GET, path, None).await {
                Ok((status, body)) if transient(status) => {
                    outage
                        .wait(anyhow::anyhow!("GET {path}: {status} {body}"))
                        .await?
                }
                Ok(answer) => return Ok(answer),
                Err(e) => outage.wait(e).await?,
            }
        }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<(StatusCode, Value)> {
        let mut request = self.http.request(method, format!("{}{path}", self.api));
        if let Some(body) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(body)?);
        }
        let response = self.send(request).await?;
        let status = response.status();
        let bytes = response.bytes().await.unwrap_or_default();
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    }

    /// Sends `request` with the cached token; a `401` drops that token, as
    /// Keycloak may have rotated its keys before it expired, and sends the
    /// request once more with a new one.
    async fn send(&self, request: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
        let again = request.try_clone();
        let used = self.token().await?;
        let response = bearer(request, used.as_deref()).send().await?;
        let (Some(used), Some(again)) = (used, again) else {
            return Ok(response);
        };
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        {
            let mut cached = self.token.lock().await;
            if cached.as_ref().is_some_and(|(token, _)| *token == used) {
                *cached = None;
            }
        }
        let fresh = self.token().await?;
        Ok(bearer(again, fresh.as_deref()).send().await?)
    }

    /// The token to send, cached until shortly before it expires, or
    /// `None` when the API takes requests without one.
    async fn token(&self) -> anyhow::Result<Option<String>> {
        let Some(credentials) = &self.credentials else {
            return Ok(None);
        };
        let mut cached = self.token.lock().await;
        if let Some((token, until)) = cached.as_ref() {
            if Instant::now() < *until {
                return Ok(Some(token.clone()));
            }
        }
        let response = self
            .http
            .post(&credentials.token_url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", credentials.client_id.as_str()),
                ("client_secret", credentials.client_secret.as_str()),
            ])
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "token: {}",
            response.status()
        );
        let body: Value = serde_json::from_slice(&response.bytes().await?)?;
        let token = body["access_token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("token: no access_token"))?
            .to_string();
        let lifetime = body["expires_in"].as_u64().unwrap_or(60).saturating_sub(30);
        *cached = Some((
            token.clone(),
            Instant::now() + Duration::from_secs(lifetime),
        ));
        Ok(Some(token))
    }
}

fn bearer(request: reqwest::RequestBuilder, token: Option<&str>) -> reqwest::RequestBuilder {
    match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

/// The last `lines` lines of `log`.
fn tail(log: &str, lines: usize) -> String {
    let all: Vec<&str> = log.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    use serde_json::json;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A sandbox API that refuses the first `full` creations with `429` and
    /// reports each sandbox running on its first poll and succeeded on the
    /// next; it counts the sandboxes alive at once.
    struct FakeApi {
        full: AtomicUsize,
        created: AtomicUsize,
        alive: AtomicUsize,
        most_alive: AtomicUsize,
        refused: AtomicUsize,
        polled: std::sync::Mutex<std::collections::HashSet<String>>,
        /// What `GET /api/sandboxes?run_id=` answers.
        listed: std::sync::Mutex<String>,
        /// What every poll of a sandbox answers instead, and how many were
        /// deleted.
        stuck: std::sync::Mutex<Option<String>>,
        deleted: AtomicUsize,
        /// Whether every `POST` is answered `400`, and how many there were.
        refusing: std::sync::atomic::AtomicBool,
        posts: AtomicUsize,
        /// How many `GET` are still answered `502`.
        broken: AtomicUsize,
        /// How many `POST` still create their sandbox and drop the connection.
        dropped: AtomicUsize,
        /// Tokens `POST /token` handed out, named `t0`, `t1`...
        tokens: AtomicUsize,
        /// Tokens the API answers `401` to.
        revoked: std::sync::Mutex<std::collections::HashSet<String>>,
    }

    impl FakeApi {
        fn answer(&self, method: &str, path: &str, token: Option<&str>) -> (u16, String) {
            if path == "/token" {
                let n = self.tokens.fetch_add(1, Ordering::SeqCst);
                return (
                    200,
                    format!(r#"{{"access_token":"t{n}","expires_in":3600}}"#),
                );
            }
            if token.is_some_and(|token| self.revoked.lock().unwrap().contains(token)) {
                return (401, "{}".into());
            }
            if method == "GET" && take(&self.broken) {
                return (502, "no leader".into());
            }
            if method == "POST" {
                self.posts.fetch_add(1, Ordering::SeqCst);
                if self.refusing.load(Ordering::SeqCst) {
                    return (400, "no".into());
                }
                if self.full.load(Ordering::SeqCst) > 0 {
                    self.full.fetch_sub(1, Ordering::SeqCst);
                    self.refused.fetch_add(1, Ordering::SeqCst);
                    return (429, "8 sandboxes are running already".into());
                }
                let id = self.created.fetch_add(1, Ordering::SeqCst);
                let alive = self.alive.fetch_add(1, Ordering::SeqCst) + 1;
                self.most_alive.fetch_max(alive, Ordering::SeqCst);
                if take(&self.dropped) {
                    *self.listed.lock().unwrap() =
                        format!(r#"[{{"id":"s{id}","state":"pending"}}]"#);
                    return (0, String::new());
                }
                return (201, format!(r#"{{"id":"s{id}"}}"#));
            }
            if path.starts_with("/api/sandboxes?") {
                return (200, self.listed.lock().unwrap().clone());
            }
            if method == "DELETE" {
                self.deleted.fetch_add(1, Ordering::SeqCst);
                return (204, String::new());
            }
            if let Some(stuck) = self.stuck.lock().unwrap().clone() {
                return (200, stuck);
            }
            let id = path.trim_start_matches("/api/sandboxes/").to_string();
            if self.polled.lock().unwrap().insert(id) {
                return (200, r#"{"state":"running"}"#.into());
            }
            let _ = self
                .alive
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            (200, r#"{"state":"succeeded"}"#.into())
        }
    }

    fn long() -> Timeouts {
        Timeouts {
            queue: Duration::from_secs(10),
            run: Duration::from_secs(10),
        }
    }

    /// Whether `left` was above zero; one less then.
    fn take(left: &AtomicUsize) -> bool {
        left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }

    async fn serve(full: usize) -> (String, Arc<FakeApi>) {
        serve_listing(full, "[]").await
    }

    async fn serve_listing(full: usize, listed: &str) -> (String, Arc<FakeApi>) {
        let api = Arc::new(FakeApi {
            full: AtomicUsize::new(full),
            created: AtomicUsize::new(0),
            alive: AtomicUsize::new(0),
            most_alive: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            polled: Default::default(),
            listed: std::sync::Mutex::new(listed.to_string()),
            stuck: Default::default(),
            deleted: AtomicUsize::new(0),
            refusing: Default::default(),
            posts: AtomicUsize::new(0),
            broken: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            tokens: AtomicUsize::new(0),
            revoked: Default::default(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = api.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let api = served.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = socket.read(&mut buf).await.unwrap();
                        request.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&request);
                        if let Some(end) = text.find("\r\n\r\n") {
                            let length = text[..end]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if request.len() >= end + 4 + length || n == 0 {
                                break;
                            }
                        }
                        if n == 0 {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&request);
                    let mut first = text.lines().next().unwrap_or("").split(' ');
                    let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
                    let token = text.lines().find_map(|line| {
                        line.strip_prefix("authorization: Bearer ")
                            .or_else(|| line.strip_prefix("Authorization: Bearer "))
                    });
                    let (status, body) = api.answer(method, path, token);
                    if status == 0 {
                        return;
                    }
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (url, api)
    }

    impl Client {
        async fn run(&self, request: &Value, timeout: Duration) -> Outcome {
            let timeouts = Timeouts {
                queue: timeout,
                run: timeout,
            };
            self.within(request, timeouts, &|_| {}).await
        }

        /// One attempt, or the sandbox of its `run_id`.
        async fn within(
            &self,
            request: &Value,
            timeouts: Timeouts,
            progress: &(dyn Fn(&Progress) + Send + Sync),
        ) -> Outcome {
            let _run = self.permit().await;
            let followed = match request["run_id"].as_str() {
                Some(run) => self.existing(run).await.unwrap(),
                None => None,
            };
            match self.attempt(request, 1, followed, timeouts, progress).await {
                Ok(ended) => ended.outcome,
                Err(e) => Outcome::Error(format!("{e:#}")),
            }
        }
    }

    pub fn client(api: String, max_runs: usize) -> Client {
        Client {
            http: reqwest::Client::new(),
            api,
            credentials: None,
            token: Mutex::new(None),
            runs: Semaphore::new(max_runs),
            full_backoff: (Duration::from_millis(10), Duration::from_millis(40)),
            outage_backoff: (Duration::from_millis(5), Duration::from_millis(20)),
            outage: Duration::from_millis(500),
            stopping: Duration::from_millis(100),
            poll: Duration::from_millis(10),
            attempt_waits: [Duration::from_millis(10); 2],
        }
    }

    #[tokio::test]
    async fn a_run_an_earlier_process_started_is_followed_instead_of_started_again() {
        let (url, api) = serve_listing(
            0,
            r#"[{"id":"s-gone","state":"stopping"},{"id":"s-old","state":"ready"}]"#,
        )
        .await;
        let outcome = client(url, 1)
            .run(
                &json!({"run_id": "ci-z4B9-4429806-e15f3d8-check"}),
                Duration::from_secs(10),
            )
            .await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(api.created.load(Ordering::SeqCst), 0);
        assert!(api.polled.lock().unwrap().contains("s-old"));
    }

    #[tokio::test]
    async fn every_new_state_of_a_run_is_reported_once() {
        let (url, _api) = serve(0).await;
        let seen = std::sync::Mutex::new(Vec::new());
        let outcome = client(url, 1)
            .within(&json!({}), long(), &|progress| {
                seen.lock()
                    .unwrap()
                    .push((progress.sandbox.to_string(), progress.state.to_string()))
            })
            .await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("s0".to_string(), "running".to_string()),
                ("s0".to_string(), "succeeded".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn of_several_sandboxes_the_one_that_has_not_ended_then_the_last_to_expire() {
        for (listed, followed) in [
            (
                r#"[{"id":"a","state":"stopping","expires_at":"2026-12-01T09:00:00Z"},{"id":"b","state":"ready","expires_at":"2026-12-01T08:00:00Z"}]"#,
                Some("b"),
            ),
            (
                r#"[{"id":"a","state":"stopping","expires_at":"2026-12-01T09:00:00Z"},{"id":"b","state":"failed","expires_at":"2026-12-01T08:00:00Z"}]"#,
                Some("a"),
            ),
            (r#"[{"id":"a","state":"stopping"}]"#, Some("a")),
            ("[]", None),
        ] {
            let (url, _) = serve_listing(0, listed).await;
            let existing = client(url, 1).existing("run").await.unwrap();
            assert_eq!(existing.as_deref(), followed, "{listed}");
        }
    }

    #[tokio::test]
    async fn an_api_that_cannot_answer_for_a_while_does_not_end_the_run() {
        let (url, api) = serve(0).await;
        api.broken.store(3, Ordering::SeqCst);
        let outcome = client(url, 1)
            .run(&json!({}), Duration::from_secs(10))
            .await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(api.broken.load(Ordering::SeqCst), 0);
        assert_eq!(api.created.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_api_that_stays_unable_to_answer_ends_the_run() {
        let (url, api) = serve(0).await;
        api.broken.store(usize::MAX, Ordering::SeqCst);
        let outcome = client(url, 1)
            .run(&json!({}), Duration::from_secs(10))
            .await;
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.contains("502")),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_creation_whose_answer_is_lost_is_followed_instead_of_sent_again() {
        let (url, api) = serve(0).await;
        api.dropped.store(1, Ordering::SeqCst);
        let outcome = client(url, 1)
            .run(
                &json!({"run_id": "ci-z4B9-4429806-e15f3d8-check"}),
                Duration::from_secs(10),
            )
            .await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(api.created.load(Ordering::SeqCst), 1);
        assert!(api.polled.lock().unwrap().contains("s0"));
    }

    #[tokio::test]
    async fn a_request_the_api_refuses_ends_the_run_at_once() {
        let (url, api) = serve(0).await;
        api.refusing.store(true, Ordering::SeqCst);
        let outcome = client(url, 1)
            .run(&json!({}), Duration::from_secs(10))
            .await;
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.contains("400")),
            "{outcome:?}"
        );
        assert_eq!(api.posts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_full_quota_is_waited_out_longer_than_an_outage() {
        let (url, api) = serve(6).await;
        let client = Client {
            outage: Duration::from_millis(1),
            ..client(url, 1)
        };
        let outcome = client.run(&json!({}), Duration::from_secs(10)).await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(api.refused.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn a_run_nobody_started_is_created() {
        let (url, api) = serve(0).await;
        let outcome = client(url, 1)
            .run(
                &json!({"run_id": "ci-z4B9-4429806-e15f3d8-check"}),
                Duration::from_secs(10),
            )
            .await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(api.created.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_full_quota_is_waited_out_instead_of_failing_the_run() {
        let (url, api) = serve(3).await;
        let outcome = client(url, 2)
            .run(&json!({}), Duration::from_secs(10))
            .await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(api.refused.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_quota_still_full_at_the_deadline_fails_the_run() {
        let (url, _) = serve(usize::MAX).await;
        let outcome = client(url, 2)
            .run(&json!({}), Duration::from_millis(100))
            .await;
        assert!(
            matches!(&outcome, Outcome::Error(e) if e.contains("429")),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_run_that_waits_too_long_for_a_node_is_deleted_and_says_so() {
        let (url, api) = serve(0).await;
        *api.stuck.lock().unwrap() = Some(r#"{"state":"pending","reason":"Unschedulable"}"#.into());
        let timeouts = Timeouts {
            queue: Duration::from_millis(60),
            run: Duration::from_secs(10),
        };
        let outcome = client(url, 1).within(&json!({}), timeouts, &|_| {}).await;
        assert_eq!(
            outcome,
            Outcome::Error("waited 0 s for a node: Unschedulable".into())
        );
        assert_eq!(api.deleted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_run_that_runs_too_long_is_deleted_and_says_so() {
        let (url, api) = serve(0).await;
        *api.stuck.lock().unwrap() = Some(r#"{"state":"ready"}"#.into());
        let timeouts = Timeouts {
            queue: Duration::from_secs(10),
            run: Duration::from_millis(60),
        };
        let asked = Instant::now();
        let outcome = client(url, 1).within(&json!({}), timeouts, &|_| {}).await;
        assert_eq!(outcome, Outcome::Error("ran for more than 0 s".into()));
        assert!(asked.elapsed() < timeouts.queue, "its own deadline");
        assert_eq!(api.deleted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_wait_for_a_node_does_not_count_as_running() {
        let (url, api) = serve(0).await;
        *api.stuck.lock().unwrap() = Some(r#"{"state":"pending"}"#.into());
        let client = client(url, 1);
        let timeouts = Timeouts {
            queue: Duration::from_secs(10),
            run: Duration::from_millis(400),
        };
        let request = json!({});
        let run = client.within(&request, timeouts, &|_| {});
        let unstick = async {
            tokio::time::sleep(Duration::from_millis(700)).await;
            *api.stuck.lock().unwrap() = None;
        };
        let (outcome, ()) = tokio::join!(run, unstick);
        assert_eq!(outcome, Outcome::Passed);
    }

    #[tokio::test]
    async fn the_broker_keeps_at_most_its_runs_at_once() {
        let (url, api) = serve(0).await;
        let client = client(url, 2);
        let request = json!({});
        let runs = (0..5).map(|_| client.run(&request, Duration::from_secs(10)));
        let outcomes = futures::future::join_all(runs).await;
        assert!(
            outcomes.iter().all(|o| *o == Outcome::Passed),
            "{outcomes:?}"
        );
        assert_eq!(api.created.load(Ordering::SeqCst), 5);
        assert_eq!(api.most_alive.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_token_the_api_refuses_is_renewed_and_the_request_sent_again() {
        let (url, api) = serve(0).await;
        api.revoked.lock().unwrap().insert("t0".into());
        let client = Client {
            credentials: Some(Credentials {
                token_url: format!("{url}/token"),
                client_id: "ferris-ci".into(),
                client_secret: "secret".into(),
            }),
            ..client(url, 1)
        };
        let outcome = client
            .run(
                &json!({"run_id": "ci-z4B9-4429806-e15f3d8-check"}),
                Duration::from_secs(10),
            )
            .await;
        assert_eq!(outcome, Outcome::Passed);
        assert_eq!(
            api.tokens.load(Ordering::SeqCst),
            2,
            "one renewal, then cached"
        );
    }

    #[test]
    fn the_tail_keeps_the_last_lines() {
        assert_eq!(tail("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail("a", 5), "a");
    }
}
