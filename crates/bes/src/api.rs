//! BES REST API under `/api/`.
//!
//! Serves builds, their events, console, targets and cache misses, the
//! cross-build target and test histories, and snapshots of the worker
//! registry and the pull-through cache. Listings are paginated server-side.
//! Storage failures are logged and answered with `500`; endpoints whose
//! backing component is not configured answer `501`.
//!
//! Every answer is limited to what the caller's tenants may see (see
//! [`rbe_core::tenant`]): a build of another tenant is `404`, listings,
//! stats and the target and test indexes (one aggregate per tenant and
//! label) leave it out, and what belongs to the whole platform (workers, the
//! externals cache) is `403` to tenant members, and open to operators and
//! to everyone without tenancy.

use std::fmt::Display;
use std::sync::Arc;

use axum::{
    extract::{FromRequestParts, Path, Query, State},
    http::{header, request::Parts, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::{get, post, put},
    Router,
};
use serde::{Deserialize, Serialize};
use tracing::error;

use crate::config::{is_invocation_id, BesConfig};
use crate::lease::{fits, LeaseRequest, WarmLeases};
use crate::models::{BuildListItem, BuildStatus, HealthResponse, TargetExecutionStatus};
use crate::profile::ProfileLookup;
use crate::storage::{BesStorage, DEFAULT_PAGE_SIZE};
use crate::warm::{warm_profiles, WarmQuery};
use rbe_core::principal::Principal;
use rbe_core::tenant::Membership;
use rbe_core::types::DigestInfo;
use rbe_fleet::WorkerRegistry;
use rbe_proxy::PullThroughCache;
use rbe_sandbox::sandbox::{Reach, SandboxError, SandboxRequest, Sandboxes};
use rbe_storage::cas::backends::ObjectStoreBackend;
use rbe_storage::cas::{CasBackend, SharedCasBackend};

/// Shared state of the BES API handlers.
#[derive(Clone)]
pub struct BesApiState {
    pub storage: BesStorage,
    pub config: BesConfig,
    /// Serves the stdout/stderr blobs Bazel uploaded for failed actions.
    pub cas: Option<SharedCasBackend>,
    /// Backs GET /api/workers with a REST snapshot of the registry.
    pub workers: Option<Arc<WorkerRegistry>>,
    /// Backs GET /api/proxy/externals with the pull-through cache listing.
    pub proxy: Option<Arc<PullThroughCache>>,
    /// Signs the URLs of POST /api/cas/urls and takes the blobs of PUT
    /// /api/cas/blobs: the CAS tier on S3.
    pub blob_store: Option<Arc<ObjectStoreBackend>>,
    /// Bounds the blobs PUT /api/cas/blobs holds in memory at once.
    pub blob_uploads: Arc<tokio::sync::Semaphore>,
    /// Backs POST /api/warm-leases and GET /api/warm-images.
    pub leases: Arc<WarmLeases>,
    /// Backs /api/sandboxes.
    pub sandboxes: Option<Arc<Sandboxes>>,
}

/// BES REST API server.
#[derive(Clone)]
pub struct BesApi {
    state: Arc<BesApiState>,
}

impl BesApi {
    /// An API backed by `storage`, with no CAS, worker registry or proxy.
    pub fn new(storage: BesStorage, config: BesConfig) -> Self {
        Self {
            state: Arc::new(BesApiState {
                storage,
                config,
                cas: None,
                workers: None,
                proxy: None,
                blob_store: None,
                blob_uploads: Arc::new(tokio::sync::Semaphore::new(PARALLEL_BLOB_UPLOADS)),
                leases: Arc::default(),
                sandboxes: None,
            }),
        }
    }

    /// Shares the leases with the leader's producer jobs.
    pub fn with_leases(mut self, leases: Arc<WarmLeases>) -> Self {
        let state = Arc::make_mut(&mut self.state);
        state.leases = leases;
        self
    }

    /// Enables `GET /api/blobs/{hash}/{size}`.
    pub fn with_cas(mut self, cas: SharedCasBackend) -> Self {
        let state = Arc::make_mut(&mut self.state);
        state.cas = Some(cas);
        self
    }

    /// Enables `POST /api/cas/urls` and `PUT /api/cas/blobs/{hash}/{size}`.
    pub fn with_blob_store(mut self, store: Arc<ObjectStoreBackend>) -> Self {
        let state = Arc::make_mut(&mut self.state);
        state.blob_store = Some(store);
        self
    }

    /// Enables `GET /api/workers`.
    pub fn with_workers(mut self, workers: Arc<WorkerRegistry>) -> Self {
        let state = Arc::make_mut(&mut self.state);
        state.workers = Some(workers);
        self
    }

    /// Enables `/api/sandboxes`.
    pub fn with_sandboxes(mut self, sandboxes: Arc<Sandboxes>) -> Self {
        let state = Arc::make_mut(&mut self.state);
        state.sandboxes = Some(sandboxes);
        self
    }

    /// Enables `GET /api/proxy/externals`.
    pub fn with_proxy(mut self, proxy: Arc<PullThroughCache>) -> Self {
        let state = Arc::make_mut(&mut self.state);
        state.proxy = Some(proxy);
        self
    }

    /// The router serving every `/api/` endpoint.
    pub fn router(&self) -> Router {
        let state = self.state.clone();
        Router::new()
            .route("/api/health", get(health_handler))
            .route("/api/stats", get(stats_handler))
            .route("/api/workers", get(list_workers_handler))
            .route("/api/builds", get(list_builds_handler))
            .route("/api/builds/{id}", get(get_build_handler))
            .route("/api/builds/{id}/events", get(get_events_handler))
            .route(
                "/api/builds/{id}/timeline",
                get(get_action_timeline_handler),
            )
            .route("/api/builds/{id}/log", get(get_log_handler))
            .route("/api/builds/{id}/inputs", get(get_build_inputs_handler))
            .route("/api/builds/{id}/profile", get(get_profile_handler))
            .route("/api/blobs/{hash}/{size}", get(get_blob_handler))
            .route("/api/cas/urls", post(blob_urls_handler))
            .route("/api/cas/blobs/{hash}/{size}", put(put_blob_handler))
            .route("/api/builds/{id}/misses", get(get_misses_handler))
            .route("/api/builds/{id}/targets", get(get_build_targets_handler))
            .route("/api/targets", get(list_targets_handler))
            .route("/api/targets/{label}", get(get_target_history_handler))
            .route("/api/tests", get(list_tests_handler))
            .route("/api/tests/{label}", get(get_test_history_handler))
            .route("/api/proxy/externals", get(list_proxy_externals_handler))
            .route("/api/warm-profiles", get(warm_profiles_handler))
            .route("/api/warm-leases", post(warm_lease_handler))
            .route("/api/warm-images", get(warm_image_handler))
            .route(
                "/api/sandboxes",
                get(list_sandboxes_handler).post(create_sandbox_handler),
            )
            .route(
                "/api/sandboxes/{id}",
                get(get_sandbox_handler).delete(delete_sandbox_handler),
            )
            .route("/api/sandboxes/{id}/log", get(sandbox_log_handler))
            .with_state(state)
    }
}

/// `result` as a JSON `200`, or a logged `500` whose log line reads
/// `"{failure}: {error}"`.
fn json_or_500<T: Serialize, E: Display>(
    result: Result<T, E>,
    failure: impl FnOnce() -> String,
) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(e) => {
            error!("{}: {}", failure(), e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn health_handler() -> Json<HealthResponse> {
    Json(HealthResponse::default())
}

/// What the caller may see: the membership of the [`Principal`] the HTTP
/// auth middleware attached, or [`Membership::Unscoped`] without HTTP auth.
pub(crate) struct Caller(pub(crate) Membership);

impl<S: Send + Sync> FromRequestParts<S> for Caller {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<Principal>()
                .map_or(Membership::Unscoped, |principal| {
                    principal.membership.clone()
                }),
        ))
    }
}

async fn stats_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
) -> impl IntoResponse {
    json_or_500(
        state.storage.stats_where(|b| caller.sees(&b.tenant)).await,
        || "Failed to compute stats".to_string(),
    )
}

async fn list_workers_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
) -> impl IntoResponse {
    if !caller.sees_platform() {
        return StatusCode::FORBIDDEN.into_response();
    }
    match &state.workers {
        Some(registry) => Json(registry.snapshot()).into_response(),
        None => StatusCode::NOT_IMPLEMENTED.into_response(),
    }
}

/// Query of `GET /api/proxy/externals`.
#[derive(Debug, Default, Deserialize)]
struct ExternalsQuery {
    /// Page size; clamped to the server maximum.
    limit: Option<usize>,
    offset: Option<usize>,
    /// Case-insensitive substring of the artifact's URL or package name.
    q: Option<String>,
    /// Only artifacts of this ecosystem (`python`, `npm`, `go`, ...).
    ecosystem: Option<String>,
    /// `downloads` (default), `size`, `newest` or `name`.
    sort: Option<String>,
}

async fn list_proxy_externals_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Query(query): Query<ExternalsQuery>,
) -> impl IntoResponse {
    if !caller.sees_platform() {
        return StatusCode::FORBIDDEN.into_response();
    }
    match &state.proxy {
        Some(cache) => {
            let ecosystem = match query.ecosystem.as_deref().filter(|e| !e.is_empty()) {
                None => None,
                Some(value) => match rbe_proxy::artifact::Ecosystem::parse(value) {
                    Some(ecosystem) => Some(ecosystem),
                    None => return StatusCode::BAD_REQUEST.into_response(),
                },
            };
            let page = cache
                .list_externals_page(
                    query.limit.unwrap_or(DEFAULT_PAGE_SIZE),
                    query.offset.unwrap_or(0),
                    query.q.as_deref().unwrap_or(""),
                    ecosystem,
                    rbe_proxy::ExternalsSort::parse(query.sort.as_deref().unwrap_or("")),
                )
                .await;
            Json(page).into_response()
        }
        None => StatusCode::NOT_IMPLEMENTED.into_response(),
    }
}

/// Query of `GET /api/builds`.
#[derive(Debug, Default, Deserialize)]
struct BuildsQuery {
    /// Exact match against the BRANCH_NAME build metadata.
    branch: Option<String>,
    /// Exact match against the PR_NUMBER build metadata.
    pr: Option<String>,
    /// Page size; clamped to the server maximum.
    limit: Option<usize>,
    /// `next_cursor` of the previous page.
    cursor: Option<String>,
    /// Only builds in this status, e.g. `in_progress`.
    status: Option<BuildStatus>,
}

/// Whether `build` carries the requested branch and pull request in its
/// build metadata. An absent filter matches every build.
fn matches_build_filters(build: &BuildListItem, branch: Option<&str>, pr: Option<&str>) -> bool {
    let metadata_matches = |key: &str, want: Option<&str>| match want {
        None => true,
        Some(want) => build.metadata.get(key).map(|v| v == want).unwrap_or(false),
    };
    metadata_matches("BRANCH_NAME", branch) && metadata_matches("PR_NUMBER", pr)
}

async fn list_builds_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Query(query): Query<BuildsQuery>,
) -> impl IntoResponse {
    let page = state
        .storage
        .list_builds_page(
            query.limit.unwrap_or(DEFAULT_PAGE_SIZE),
            query.cursor.as_deref(),
            |b| {
                caller.sees(&b.tenant)
                    && query.status.is_none_or(|status| b.status == status)
                    && matches_build_filters(b, query.branch.as_deref(), query.pr.as_deref())
            },
        )
        .await;
    json_or_500(page, || "Failed to list builds".to_string())
}

/// The Bazel servers worth keeping warm for the CI jobs the caller may see
/// ([`crate::warm`]).
async fn warm_profiles_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Query(query): Query<WarmQuery>,
) -> impl IntoResponse {
    json_or_500(
        warm_profiles(&state.storage, &query, |b| caller.sees(&b.tenant)).await,
        || "Failed to compute the warm profiles".to_string(),
    )
}

/// Leases a warm profile the caller may see to one of its producers
/// ([`crate::lease`]).
async fn warm_lease_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    principal: Option<axum::Extension<Principal>>,
    Json(request): Json<LeaseRequest>,
) -> impl IntoResponse {
    if request.producer.is_empty() {
        return (StatusCode::BAD_REQUEST, "producer is required").into_response();
    }
    let profiles = match state.leases.profiles(&state.storage).await {
        Ok(profiles) => profiles,
        Err(e) => {
            error!("Failed to compute the warm profiles: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let eligible: Vec<_> = profiles
        .profiles
        .iter()
        .filter(|p| caller.sees(&p.tenant) && fits(p, &request.repos, &request.cache_dir))
        .cloned()
        .collect();
    let caller_name = principal.map(|p| p.0.name).unwrap_or_default();
    let holder = format!("{caller_name}/{}", request.producer);
    Json(state.leases.lease(&holder, &request, &eligible)).into_response()
}

/// The [`Sandboxes`] a caller may manage, with its name for the audit
/// annotation and whose sandboxes it reaches: a Keycloak token carrying
/// the sandbox role reaches its own, an operator's everyone's, and anyone
/// reaches every sandbox when HTTP auth is off. `501` without sandboxes,
/// `403` for any other caller.
struct SandboxCaller(Arc<Sandboxes>, String, bool);

impl SandboxCaller {
    fn reach(&self) -> Reach<'_> {
        if self.2 {
            Reach::Everyone
        } else {
            Reach::Owner(&self.1)
        }
    }
}

impl FromRequestParts<Arc<BesApiState>> for SandboxCaller {
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<BesApiState>,
    ) -> Result<Self, Self::Rejection> {
        let sandboxes = state.sandboxes.clone().ok_or(StatusCode::NOT_IMPLEMENTED)?;
        match parts.extensions.get::<Principal>() {
            Some(principal) if principal.sandboxes => Ok(Self(
                sandboxes,
                principal.name.clone(),
                principal.membership == Membership::Operator,
            )),
            None if sandboxes.open() => Ok(Self(sandboxes, "anonymous".to_string(), true)),
            _ => Err(StatusCode::FORBIDDEN),
        }
    }
}

fn sandbox_error_response(error: SandboxError) -> Response {
    match error {
        SandboxError::Invalid(why) => (StatusCode::BAD_REQUEST, why).into_response(),
        SandboxError::NotFound => StatusCode::NOT_FOUND.into_response(),
        SandboxError::Full(max) => (
            StatusCode::TOO_MANY_REQUESTS,
            format!("{max} sandboxes are running already"),
        )
            .into_response(),
        SandboxError::Kubernetes(e) => {
            error!("sandboxes: {e:#}");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

/// Query of `GET /api/sandboxes`.
#[derive(Debug, Deserialize)]
struct SandboxListQuery {
    #[serde(default)]
    run_id: Option<String>,
}

async fn list_sandboxes_handler(
    caller: SandboxCaller,
    Query(query): Query<SandboxListQuery>,
) -> Response {
    let run = match query.run_id.as_deref() {
        None => None,
        Some(run)
            if !run.is_empty()
                && run
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) =>
        {
            Some(run)
        }
        Some(_) => return (StatusCode::BAD_REQUEST, "invalid run_id").into_response(),
    };
    match caller.0.list(run, caller.reach()).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => sandbox_error_response(e),
    }
}

/// Starts a sandbox ([`rbe_sandbox::sandbox`]); `201` with its state.
async fn create_sandbox_handler(
    SandboxCaller(sandboxes, owner, _): SandboxCaller,
    Json(request): Json<SandboxRequest>,
) -> Response {
    match sandboxes.create(&request, &owner).await {
        Ok(sandbox) => (StatusCode::CREATED, Json(sandbox)).into_response(),
        Err(e) => sandbox_error_response(e),
    }
}

async fn get_sandbox_handler(caller: SandboxCaller, Path(id): Path<String>) -> Response {
    match caller.0.get(&id, caller.reach()).await {
        Ok(sandbox) => Json(sandbox).into_response(),
        Err(e) => sandbox_error_response(e),
    }
}

/// The output of a sandbox's container as plain text, while its pod exists.
async fn sandbox_log_handler(caller: SandboxCaller, Path(id): Path<String>) -> Response {
    match caller.0.log(&id, caller.reach()).await {
        Ok(log) => (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            log,
        )
            .into_response(),
        Err(e) => sandbox_error_response(e),
    }
}

async fn delete_sandbox_handler(caller: SandboxCaller, Path(id): Path<String>) -> Response {
    match caller.0.delete(&id, caller.reach()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => sandbox_error_response(e),
    }
}

/// Query of `GET /api/warm-images`.
#[derive(Debug, Deserialize)]
struct WarmImageQuery {
    job: String,
    #[serde(default)]
    repo: Option<String>,
    /// With `repo`, answer the repository's newest image when no profile
    /// serves the job ([`WarmLeases::any_image_for`]).
    #[serde(default)]
    fallback: bool,
}

/// The published image that serves a CI job, `404` when none does.
async fn warm_image_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Query(query): Query<WarmImageQuery>,
) -> impl IntoResponse {
    let profiles = match state.leases.profiles(&state.storage).await {
        Ok(profiles) => profiles,
        Err(e) => {
            error!("Failed to compute the warm profiles: {e:#}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let served = state
        .leases
        .image_for(&profiles, &query.job, query.repo.as_deref(), |tenant| {
            caller.sees(tenant)
        })
        .or_else(|| {
            let repo = query.repo.as_deref().filter(|_| query.fallback)?;
            state
                .leases
                .any_image_for(&profiles, repo, |tenant| caller.sees(tenant))
        });
    match served {
        Some(image) => Json(image).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The `{id}` of a `/api/builds/{id}` route. An id that is not an
/// invocation id ([`is_invocation_id`]) is `404`: no build can have it, and
/// it never reaches a path under the BES data directory. So is a build the
/// caller may not see, the same answer as one that does not exist.
struct InvocationPath(String);

impl FromRequestParts<Arc<BesApiState>> for InvocationPath {
    type Rejection = StatusCode;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<BesApiState>,
    ) -> Result<Self, Self::Rejection> {
        let Path(id) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(|_| StatusCode::NOT_FOUND)?;
        if !is_invocation_id(&id) {
            return Err(StatusCode::NOT_FOUND);
        }
        let Ok(Caller(caller)) = Caller::from_request_parts(parts, state).await;
        let visible = match state.storage.tenant_of(&id) {
            Some(tenant) => caller.sees(&tenant),
            None => caller.sees_platform(),
        };
        if visible {
            Ok(Self(id))
        } else {
            Err(StatusCode::NOT_FOUND)
        }
    }
}

async fn get_build_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
) -> impl IntoResponse {
    match state.storage.get_build(&id).await {
        Ok(Some(summary)) => Json(summary).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            error!("Failed to get build {}: {}", id, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn get_build_inputs_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
) -> impl IntoResponse {
    match state.storage.get_build_inputs(&id).await {
        Ok(Some(inputs)) => Json(inputs).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            error!("Failed to read the inputs of build {}: {}", id, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The build's Bazel profile summarized for a Gantt chart: 404 when the
/// build announced no profile, 410 when the CAS no longer holds it.
async fn get_profile_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
) -> impl IntoResponse {
    let Some(cas) = &state.cas else {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    };
    match crate::profile::load(&state.storage, cas, &id).await {
        Ok(ProfileLookup::Found(profile)) => Json(profile).into_response(),
        Ok(ProfileLookup::NotAnnounced) => StatusCode::NOT_FOUND.into_response(),
        Ok(ProfileLookup::Evicted) => StatusCode::GONE.into_response(),
        Ok(ProfileLookup::Unreadable(e)) => {
            error!("Failed to parse the profile of {}: {}", id, e);
            StatusCode::UNPROCESSABLE_ENTITY.into_response()
        }
        Err(e) => {
            error!("Failed to load the profile of {}: {}", id, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Query of `GET /api/builds/{id}/events`.
#[derive(Debug, Default, Deserialize)]
struct EventsQuery {
    /// Only the events worth reading: command, metadata, failures, finish.
    #[serde(default)]
    important: bool,
}

async fn get_events_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
    Query(query): Query<EventsQuery>,
) -> impl IntoResponse {
    json_or_500(state.storage.get_events(&id, query.important).await, || {
        format!("Failed to get events for {}", id)
    })
}

async fn get_action_timeline_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
) -> impl IntoResponse {
    json_or_500(state.storage.get_action_timeline(&id).await, || {
        format!("Failed to build action timeline for {}", id)
    })
}

async fn get_log_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
) -> impl IntoResponse {
    match state.storage.get_console(&id).await {
        Ok(text) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response(),
        Err(e) => {
            error!("Failed to get log for {}: {}", id, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// A CAS blob as text; used for the stdout and stderr of failed actions.
async fn get_blob_handler(
    State(state): State<Arc<BesApiState>>,
    Path((hash, size)): Path<(String, i64)>,
) -> impl IntoResponse {
    let Some(cas) = &state.cas else {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    };
    let Ok(digest) = DigestInfo::new(&hash, size) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match cas.read_stream(&digest, 0, None).await {
        Ok(Some(stream)) => (
            [
                (
                    header::CONTENT_TYPE,
                    "text/plain; charset=utf-8".to_string(),
                ),
                (header::CONTENT_LENGTH, digest.size.to_string()),
            ],
            axum::body::Body::from_stream(stream),
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            error!("Failed to read blob {}/{}: {}", hash, size, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Digests one `POST /api/cas/urls` may ask for.
const MAX_BLOB_URLS: usize = 1000;

/// Largest blob `PUT /api/cas/blobs` takes: a warm image chunk is at most
/// 64 MiB before compression.
const MAX_BLOB_UPLOAD_BYTES: usize = 256 << 20;

/// Blobs `PUT /api/cas/blobs` holds in memory at once, across callers.
const PARALLEL_BLOB_UPLOADS: usize = 8;

/// How long a URL of `POST /api/cas/urls` stays valid.
const BLOB_URL_TTL: std::time::Duration = std::time::Duration::from_secs(900);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct BlobRef {
    hash: String,
    size_bytes: i64,
}

#[derive(Debug, Deserialize)]
struct BlobUrlsRequest {
    digests: Vec<BlobRef>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BlobUrl {
    #[serde(flatten)]
    digest: BlobRef,
    /// `None` when the blob is not on S3.
    url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BlobUrls {
    expires_in_secs: u64,
    urls: Vec<BlobUrl>,
}

/// URLs that read CAS blobs straight from S3, so a client downloading
/// gigabytes, such as a warm image, does not pull them through this server.
/// The CAS is shared by content ([`rbe_core::tenant`]): any caller may
/// read a blob whose digest it knows, here as over ByteStream.
async fn blob_urls_handler(
    State(state): State<Arc<BesApiState>>,
    Json(request): Json<BlobUrlsRequest>,
) -> impl IntoResponse {
    let Some(store) = &state.blob_store else {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    };
    if request.digests.len() > MAX_BLOB_URLS {
        return (
            StatusCode::BAD_REQUEST,
            format!("at most {MAX_BLOB_URLS} digests per request"),
        )
            .into_response();
    }
    let Ok(digests) = request
        .digests
        .iter()
        .map(|d| DigestInfo::new(&d.hash, d.size_bytes))
        .collect::<Result<Vec<_>, _>>()
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let missing = match store.find_missing(&digests).await {
        Ok(missing) => missing,
        Err(e) => {
            error!("Failed to look up {} blobs on S3: {}", digests.len(), e);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let mut urls = Vec::with_capacity(digests.len());
    for (digest, requested) in digests.iter().zip(request.digests) {
        let url = if missing.contains(digest) {
            None
        } else {
            match store.signed_read_url(digest, BLOB_URL_TTL).await {
                Ok(url) => url,
                Err(e) => {
                    error!("Failed to sign a URL for {}: {}", requested.hash, e);
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        };
        urls.push(BlobUrl {
            digest: requested,
            url,
        });
    }
    Json(BlobUrls {
        expires_in_secs: BLOB_URL_TTL.as_secs(),
        urls,
    })
    .into_response()
}

/// Stores a blob straight in the CAS tier on S3, without this server's
/// disk, once its bytes match its digest: the chunks of the warm images a
/// producer pushes, which jobs read from S3 and builds never ask this server
/// for, and which only took the disk's room from the blobs builds do read.
/// S3 then holds the blob whatever the disk held before, so a producer that
/// found a chunk missing there can put it back. Answers `204` when stored,
/// `400` when the bytes do not match the digest or exceed
/// [`MAX_BLOB_UPLOAD_BYTES`], `501` without an S3 tier.
async fn put_blob_handler(
    State(state): State<Arc<BesApiState>>,
    Path((hash, size)): Path<(String, i64)>,
    body: axum::body::Body,
) -> impl IntoResponse {
    let Some(store) = &state.blob_store else {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    };
    let Ok(digest) = DigestInfo::new(&hash, size) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if usize::try_from(size)
        .ok()
        .is_none_or(|size| size > MAX_BLOB_UPLOAD_BYTES)
    {
        return (
            StatusCode::BAD_REQUEST,
            format!("blobs over {MAX_BLOB_UPLOAD_BYTES} bytes go over ByteStream"),
        )
            .into_response();
    }
    let Ok(_slot) = state.blob_uploads.acquire().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let data = match axum::body::to_bytes(body, MAX_BLOB_UPLOAD_BYTES).await {
        Ok(data) => data,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    match store.write(&digest, data).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(
            e @ (rbe_storage::cas::CasError::InvalidDigest(_)
            | rbe_storage::cas::CasError::DigestMismatch { .. }),
        ) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        Err(e) => {
            error!("Failed to store {} on S3: {}", hash, e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn get_misses_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
) -> impl IntoResponse {
    json_or_500(state.storage.get_misses(&id).await, || {
        format!("Failed to get misses for {}", id)
    })
}

async fn get_build_targets_handler(
    State(state): State<Arc<BesApiState>>,
    InvocationPath(id): InvocationPath,
) -> impl IntoResponse {
    json_or_500(state.storage.get_build_targets(&id).await, || {
        format!("Failed to get targets for build {}", id)
    })
}

/// Query of `GET /api/targets` and `GET /api/tests`; `status` applies to
/// targets only.
#[derive(Debug, Deserialize)]
struct LabelsQuery {
    /// Page size; clamped to the server maximum.
    limit: Option<usize>,
    offset: Option<usize>,
    /// Case-insensitive substring of the label (or target kind).
    q: Option<String>,
    /// Latest status to keep: success, failure, cached or dependency.
    status: Option<TargetExecutionStatus>,
}

/// A listing of the per-label aggregates, flagged while a restarted replica
/// is still loading them: until then it shows only what ran since.
#[derive(Serialize)]
struct HistoryPage<T> {
    #[serde(flatten)]
    page: T,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    loading: bool,
}

fn history_page<T>(storage: &BesStorage, page: T) -> HistoryPage<T> {
    HistoryPage {
        page,
        loading: !storage.history_loaded(),
    }
}

async fn list_targets_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Query(query): Query<LabelsQuery>,
) -> impl IntoResponse {
    let page = state
        .storage
        .list_targets_page(
            query.limit.unwrap_or(DEFAULT_PAGE_SIZE),
            query.offset.unwrap_or(0),
            query.q.as_deref().unwrap_or(""),
            query.status,
            |tenant| caller.sees(tenant),
        )
        .await
        .map(|page| history_page(&state.storage, page));
    json_or_500(page, || "Failed to list targets".to_string())
}

/// Executions a history request answers when it names no `limit`.
const HISTORY_PAGE: usize = 200;
/// The most executions one history request answers.
const HISTORY_PAGE_MAX: usize = 1000;

/// `limit` and `offset` of a history request: a page of the newest records
/// first, as a label with thousands of executions over the retention made
/// one unbounded answer the browser gave up on.
#[derive(Debug, Deserialize)]
struct HistoryQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

impl HistoryQuery {
    fn limit(&self) -> usize {
        self.limit
            .unwrap_or(HISTORY_PAGE)
            .clamp(1, HISTORY_PAGE_MAX)
    }

    fn offset(&self) -> usize {
        self.offset.unwrap_or(0)
    }
}

async fn get_target_history_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Path(label): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> impl IntoResponse {
    let platform = caller.sees_platform();
    let page = state
        .storage
        .get_target_history_page(
            &label,
            query.limit(),
            query.offset(),
            move |tenant| caller.sees(tenant),
            platform,
        )
        .await;
    json_or_500(page, || {
        format!("Failed to get target history for {}", label)
    })
}

async fn list_tests_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Query(query): Query<LabelsQuery>,
) -> impl IntoResponse {
    let page = state
        .storage
        .list_tests_page(
            query.limit.unwrap_or(DEFAULT_PAGE_SIZE),
            query.offset.unwrap_or(0),
            query.q.as_deref().unwrap_or(""),
            |tenant| caller.sees(tenant),
        )
        .await
        .map(|page| history_page(&state.storage, page));
    json_or_500(page, || "Failed to list tests".to_string())
}

async fn get_test_history_handler(
    State(state): State<Arc<BesApiState>>,
    Caller(caller): Caller,
    Path(label): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> impl IntoResponse {
    let platform = caller.sees_platform();
    let page = state
        .storage
        .get_test_history_page(
            &label,
            query.limit(),
            query.offset(),
            move |tenant| caller.sees(tenant),
            platform,
        )
        .await;
    json_or_500(page, || format!("Failed to get test history for {}", label))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use rbe_fleet::WorkerState;
    use std::time::Instant;
    use tower::ServiceExt;

    async fn api_with_workers(workers: Option<Arc<WorkerRegistry>>) -> Router {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let api = BesApi::new(storage, BesConfig::default());
        match workers {
            Some(workers) => api.with_workers(workers),
            None => api,
        }
        .router()
    }

    #[tokio::test]
    async fn a_target_history_answers_a_bounded_page_of_its_newest_executions() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut lines = String::new();
        for i in 0..1500 {
            let execution = serde_json::json!({
                "label": "//a:lib", "target_kind": "rust_library", "invocation_id": format!("inv-{i}"),
                "status": "success", "tags": [], "build_start_time": null, "build_end_time": null
            });
            lines.push_str(&execution.to_string());
            lines.push('\n');
        }
        std::fs::write(temp.path().join("targets.jsonl"), lines).unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        storage.warm_up().await.unwrap();
        storage.wait_label_index().await;
        let app = BesApi::new(storage, BesConfig::default()).router();
        let page = |query: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(format!("/api/targets/%2F%2Fa%3Alib{query}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };

        let default = page("").await;
        assert_eq!(default["total"], 1500);
        assert_eq!(default["items"].as_array().unwrap().len(), HISTORY_PAGE);
        assert_eq!(default["items"][0]["invocation_id"], "inv-1499");
        let capped = page("?limit=5000").await;
        assert_eq!(capped["items"].as_array().unwrap().len(), HISTORY_PAGE_MAX);
        let next = page("?limit=200&offset=200").await;
        assert_eq!(next["items"][0]["invocation_id"], "inv-1299");
    }

    fn registry_with_one_worker() -> Arc<WorkerRegistry> {
        let registry = Arc::new(WorkerRegistry::new());
        let (assignment_tx, _assignment_rx) = tokio::sync::mpsc::channel(1);
        registry.register(rbe_fleet::WorkerInfo {
            worker_id: "worker-1".to_string(),
            worker_type: "default".to_string(),
            labels: vec!["os=linux".to_string()],
            state: WorkerState::Idle,
            capacity: 1,
            running: vec![],
            last_heartbeat: Instant::now(),
            assignment_tx,
            tenant: None,
        });
        registry
    }

    async fn get(router: Router, path: &str) -> axum::response::Response {
        router
            .oneshot(
                axum::http::Request::builder()
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    /// A CAS that only streams: reading a blob whole fails, as a blob
    /// handler that buffered it would.
    struct StreamOnly(ObjectStoreBackend);

    #[async_trait::async_trait]
    impl CasBackend for StreamOnly {
        async fn contains(&self, digest: &DigestInfo) -> rbe_storage::cas::CasResult<bool> {
            self.0.contains(digest).await
        }
        async fn read(&self, _: &DigestInfo) -> rbe_storage::cas::CasResult<Option<bytes::Bytes>> {
            Err(rbe_storage::cas::CasError::Storage(
                "read whole".to_string(),
            ))
        }
        async fn read_stream(
            &self,
            digest: &DigestInfo,
            offset: usize,
            limit: Option<usize>,
        ) -> rbe_storage::cas::CasResult<
            Option<futures::stream::BoxStream<'static, rbe_storage::cas::CasResult<bytes::Bytes>>>,
        > {
            self.0.read_stream(digest, offset, limit).await
        }
        async fn write(
            &self,
            digest: &DigestInfo,
            data: bytes::Bytes,
        ) -> rbe_storage::cas::CasResult<()> {
            self.0.write(digest, data).await
        }
        async fn write_stream(
            &self,
            digest: &DigestInfo,
            stream: futures::stream::BoxStream<'static, rbe_storage::cas::CasResult<bytes::Bytes>>,
        ) -> rbe_storage::cas::CasResult<()> {
            self.0.write_stream(digest, stream).await
        }
        async fn delete(&self, digest: &DigestInfo) -> rbe_storage::cas::CasResult<()> {
            self.0.delete(digest).await
        }
        async fn local_path(
            &self,
            digest: &DigestInfo,
        ) -> rbe_storage::cas::CasResult<Option<std::path::PathBuf>> {
            self.0.local_path(digest).await
        }
    }

    #[tokio::test]
    async fn a_blob_is_streamed_without_holding_it_whole() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let cas = StreamOnly(ObjectStoreBackend::new(
            Arc::new(object_store::memory::InMemory::new()),
            "",
        ));
        let log = bytes::Bytes::from(vec![b'x'; 3 << 20]);
        let digest = DigestInfo::from_bytes(&log);
        cas.write(&digest, log.clone()).await.unwrap();
        let router = BesApi::new(storage, BesConfig::default())
            .with_cas(Arc::new(cas))
            .router();

        let response = get(
            router.clone(),
            &format!("/api/blobs/{}/{}", digest.hash_to_string(), digest.size),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            digest.size.to_string().as_str()
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, log);

        let missing = DigestInfo::from_bytes(b"not in the CAS");
        let response = get(
            router,
            &format!("/api/blobs/{}/{}", missing.hash_to_string(), missing.size),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn put_blob_stores_on_s3_only_the_bytes_of_its_digest() {
        let store = Arc::new(ObjectStoreBackend::new(
            Arc::new(object_store::memory::InMemory::new()),
            "prod/",
        ));
        let chunk = bytes::Bytes::from_static(b"a warm image chunk");
        let digest = DigestInfo::from_bytes(&chunk);
        let put = |path: String, body: bytes::Bytes| {
            axum::http::Request::builder()
                .method("PUT")
                .uri(path)
                .body(Body::from(body))
                .unwrap()
        };
        let path = format!("/api/cas/blobs/{}/{}", digest.hash_to_string(), digest.size);

        let router = api_with_workers(None).await;
        let response = router
            .oneshot(put(path.clone(), chunk.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);

        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let router = BesApi::new(storage, BesConfig::default())
            .with_blob_store(store.clone())
            .router();
        let forged = bytes::Bytes::from_static(b"other bytes, same size");
        let response = router
            .clone()
            .oneshot(put(path.clone(), forged.slice(..chunk.len())))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!store.contains(&digest).await.unwrap());

        let oversized = format!(
            "/api/cas/blobs/{}/{}",
            digest.hash_to_string(),
            MAX_BLOB_UPLOAD_BYTES + 1
        );
        let response = router
            .clone()
            .oneshot(put(oversized, chunk.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let response = router.oneshot(put(path, chunk.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(store.read(&digest).await.unwrap(), Some(chunk));
    }

    #[tokio::test]
    async fn blob_urls_sign_the_blobs_on_s3_and_leave_out_the_rest() {
        let s3 = Arc::new(
            object_store::aws::AmazonS3Builder::new()
                .with_region("us-east-1")
                .with_bucket_name("bucket")
                .with_access_key_id("key")
                .with_secret_access_key("secret")
                .build()
                .unwrap(),
        );
        let store = Arc::new(
            ObjectStoreBackend::new(Arc::new(object_store::memory::InMemory::new()), "prod/")
                .with_signer(s3),
        );
        let stored = bytes::Bytes::from_static(b"stored chunk");
        let stored_digest = DigestInfo::from_bytes(&stored);
        store.write(&stored_digest, stored).await.unwrap();
        let absent = DigestInfo::from_bytes(b"absent chunk");
        let blob = |d: &DigestInfo| BlobRef {
            hash: d.hash_to_string(),
            size_bytes: d.size,
        };
        let request = |body: String| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/cas/urls")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let router = api_with_workers(None).await;
        let unsigned = router
            .clone()
            .oneshot(request(r#"{"digests": []}"#.to_string()))
            .await
            .unwrap();
        assert_eq!(unsigned.status(), StatusCode::NOT_IMPLEMENTED);

        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let router = BesApi::new(storage, BesConfig::default())
            .with_blob_store(store)
            .router();
        let body = serde_json::json!({"digests": [blob(&stored_digest), blob(&absent)]});
        let response = router
            .clone()
            .oneshot(request(body.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let answer: BlobUrls = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(answer.expires_in_secs, 900);
        assert_eq!(answer.urls[0].digest, blob(&stored_digest));
        assert!(answer.urls[0]
            .url
            .as_deref()
            .unwrap()
            .contains(&format!("/prod/cas/{}?", stored_digest.hash_to_string())));
        assert_eq!(answer.urls[1].digest, blob(&absent));
        assert_eq!(answer.urls[1].url, None);

        let too_many = vec![blob(&absent); MAX_BLOB_URLS + 1];
        let response = router
            .oneshot(request(
                serde_json::json!({ "digests": too_many }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_producer_leases_a_profile_and_its_image_serves_the_job() {
        use crate::warm::{tests::record, JOB_NAME_KEY};
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        for i in 0..6 {
            record(
                &storage,
                &format!("lint-{i}"),
                &[(JOB_NAME_KEY, "quality:lint")],
                "/ob/lint",
                i,
            )
            .await;
        }
        let router = BesApi::new(storage, BesConfig::default()).router();
        let lease = |body: serde_json::Value| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/warm-leases")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let json = |response: axum::response::Response| async move {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };

        let nameless = router
            .clone()
            .oneshot(lease(serde_json::json!({})))
            .await
            .unwrap();
        assert_eq!(nameless.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let anonymous = router
            .clone()
            .oneshot(lease(serde_json::json!({"producer": ""})))
            .await
            .unwrap();
        assert_eq!(anonymous.status(), StatusCode::BAD_REQUEST);

        let first = router
            .clone()
            .oneshot(lease(
                serde_json::json!({"producer": "p0", "cache_dir": "/"}),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first = json(first).await;
        let id = first["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(
            first["profile"]["startup_options"][0],
            "--output_base=/ob/lint"
        );
        let elsewhere = json(
            router
                .clone()
                .oneshot(lease(serde_json::json!({"producer": "p1"})))
                .await
                .unwrap(),
        )
        .await;
        assert!(elsewhere["profile"].is_null(), "p0 holds the only profile");

        let none = get(router.clone(), "/api/warm-images?job=quality:lint").await;
        assert_eq!(none.status(), StatusCode::NOT_FOUND);
        let renewed = json(
            router
                .clone()
                .oneshot(lease(serde_json::json!({
                    "producer": "p0",
                    "current": id,
                    "published": {"image": "warm/lint", "commit": "abc", "generation": "7"},
                })))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(renewed["profile"]["id"], id.as_str());
        let image = get(
            router.clone(),
            "/api/warm-images?job=quality:lint&repo=https://git/acme",
        )
        .await;
        assert_eq!(image.status(), StatusCode::OK);
        let image = json(image).await;
        assert_eq!(image["image"], "warm/lint");
        assert_eq!(image["commit"], "abc");
        assert_eq!(image["profile"]["id"], id.as_str());
        let other = get(router, "/api/warm-images?job=quality:build").await;
        assert_eq!(other.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn builds_endpoint_filters_by_status() {
        use rbe_proto::build::bazel::build_event_stream::{build_event::Payload, BuildStarted};
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        storage
            .store_event(
                "running",
                rbe_proto::build::bazel::build_event_stream::BuildEvent {
                    payload: Some(Payload::Started(BuildStarted {
                        uuid: "running".to_string(),
                        command: "build".to_string(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let router = BesApi::new(storage, BesConfig::default()).router();
        for (status, expected) in [("in_progress", 1), ("success", 0)] {
            let response = get(router.clone(), &format!("/api/builds?status={status}")).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(page["total"], expected, "{status}");
        }
    }

    #[tokio::test]
    async fn each_tenant_sees_only_its_builds_and_operators_the_platform() {
        use rbe_core::principal::Role;
        use rbe_core::tenant::Tenant;
        use rbe_proto::build::bazel::build_event_stream::{build_event::Payload, BuildStarted};
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let acme_build = "11111111-1111-1111-1111-111111111111";
        let globex_build = "22222222-2222-2222-2222-222222222222";
        for (id, tenant) in [(acme_build, "acme"), (globex_build, "globex")] {
            storage
                .claim_tenant(id, &Tenant::parse(tenant).unwrap())
                .await
                .unwrap();
            storage
                .store_event(
                    id,
                    rbe_proto::build::bazel::build_event_stream::BuildEvent {
                        payload: Some(Payload::Started(BuildStarted {
                            uuid: id.to_string(),
                            command: "build".to_string(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        let router = BesApi::new(storage, BesConfig::default())
            .with_workers(registry_with_one_worker())
            .router();
        let call = |membership: Membership, path: String| {
            let router = router.clone();
            async move {
                let response = router
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(path)
                            .extension(Principal {
                                role: Role::Client,
                                name: "static:test".to_string(),
                                membership,
                                sandboxes: false,
                            })
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&body).ok(),
                )
            }
        };
        let acme = || Membership::Of(vec![Tenant::parse("acme").unwrap()]);

        let (status, page) = call(acme(), "/api/builds".into()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page.unwrap()["total"], 1);
        assert_eq!(
            call(acme(), format!("/api/builds/{acme_build}")).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(acme(), format!("/api/builds/{globex_build}")).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(acme(), format!("/api/builds/{globex_build}/log"))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(acme(), "/api/stats".into()).await.1.unwrap()["total_builds"],
            1
        );
        for platform in ["/api/workers", "/api/proxy/externals"] {
            assert_eq!(
                call(acme(), platform.into()).await.0,
                StatusCode::FORBIDDEN,
                "{platform}"
            );
        }

        assert_eq!(
            call(Membership::Operator, "/api/builds".into())
                .await
                .1
                .unwrap()["total"],
            2
        );
        assert_eq!(
            call(Membership::Operator, "/api/workers".into()).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(Membership::Unscoped, "/api/builds".into())
                .await
                .1
                .unwrap()["total"],
            0,
            "without a tenant, only the shared namespace"
        );
    }

    #[tokio::test]
    async fn target_and_test_listings_say_when_the_history_is_still_loading() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let router = BesApi::new(storage.clone(), BesConfig::default()).router();
        let loading = |path: &'static str| {
            let router = router.clone();
            async move {
                let response = get(router, path).await;
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
                page["loading"].as_bool().unwrap_or(false)
            }
        };
        assert!(loading("/api/targets").await);
        assert!(loading("/api/tests").await);
        storage.warm_up().await.unwrap();
        assert!(!loading("/api/targets").await);
        assert!(!loading("/api/tests").await);
    }

    #[tokio::test]
    async fn workers_endpoint_returns_the_registry_snapshot() {
        let router = api_with_workers(Some(registry_with_one_worker())).await;
        let response = get(router, "/api/workers").await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let workers: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0]["worker_id"], "worker-1");
        assert_eq!(workers[0]["state"], "idle");
    }

    #[tokio::test]
    async fn a_build_id_outside_the_data_directory_is_not_found() {
        for path in [
            "/api/builds/..%2F..%2Fetc/events",
            "/api/builds/%2Fetc%2Fpasswd/log",
            "/api/builds/by-label/targets",
        ] {
            let response = get(api_with_workers(None).await, path).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn workers_endpoint_without_a_registry_is_not_implemented() {
        let router = api_with_workers(None).await;
        let response = get(router, "/api/workers").await;
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    }

    async fn api_with_proxy(cache: Option<Arc<PullThroughCache>>) -> (Router, tempfile::TempDir) {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = BesStorage::new(BesConfig {
            data_dir: temp.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let api = BesApi::new(storage, BesConfig::default());
        let router = match cache {
            Some(cache) => api.with_proxy(cache),
            None => api,
        }
        .router();
        (router, temp)
    }

    #[tokio::test]
    async fn externals_endpoint_lists_artifacts_with_download_counts() {
        let temp = tempfile::TempDir::new().unwrap();
        let config = rbe_proxy::ProxyConfig {
            dir: temp.path().to_path_buf(),
            ..Default::default()
        };
        let cache = PullThroughCache::new(config, Arc::new(rbe_metrics::Metrics::new()))
            .await
            .unwrap();

        let url = "https://github.com/example/tool/releases/download/v1/tool.tar.gz";
        let key = rbe_proxy::store::ProxyStore::cache_key(url);
        cache
            .index()
            .insert(
                key.clone(),
                Arc::new(rbe_proxy::BlobMeta {
                    url: url.to_string(),
                    size: 1024,
                    sha256_hex: "ab".repeat(32),
                    content_type: None,
                    etag: None,
                    fetched_at_unix: 1_700_000_000,
                    immutable: true,
                    downloads: 0,
                }),
            )
            .await;
        cache.index().record_download(&key);
        cache.index().record_download(&key);
        cache.index().record_download(&key);

        let (router, _temp) = api_with_proxy(Some(cache)).await;
        let response = get(router, "/api/proxy/externals").await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(page["total"], 1);
        let externals = page["items"].as_array().unwrap();
        assert_eq!(externals.len(), 1);
        assert_eq!(externals[0]["url"], url);
        assert_eq!(externals[0]["downloads"], 3);
        assert_eq!(externals[0]["immutable"], true);
        assert_eq!(externals[0]["size"], 1024);
    }

    #[tokio::test]
    async fn externals_endpoint_without_a_proxy_is_not_implemented() {
        let (router, _temp) = api_with_proxy(None).await;
        let response = get(router, "/api/proxy/externals").await;
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[tokio::test]
    async fn externals_endpoint_paginates_and_filters_by_url() {
        let temp = tempfile::TempDir::new().unwrap();
        let config = rbe_proxy::ProxyConfig {
            dir: temp.path().to_path_buf(),
            ..Default::default()
        };
        let cache = PullThroughCache::new(config, Arc::new(rbe_metrics::Metrics::new()))
            .await
            .unwrap();

        for (i, url) in [
            "https://github.com/example/one/release.tar.gz",
            "https://registry.npmjs.org/left-pad/-/left-pad-1.0.0.tgz",
            "https://crates.io/api/v1/crates/serde/1.0.0/download",
        ]
        .into_iter()
        .enumerate()
        {
            let key = rbe_proxy::store::ProxyStore::cache_key(url);
            cache
                .index()
                .insert(
                    key,
                    Arc::new(rbe_proxy::BlobMeta {
                        url: url.to_string(),
                        size: 100 + i as u64,
                        sha256_hex: format!("{:064x}", i),
                        content_type: None,
                        etag: None,
                        fetched_at_unix: 1_700_000_000,
                        immutable: true,
                        downloads: 0,
                    }),
                )
                .await;
        }

        let (router, _temp) = api_with_proxy(Some(cache)).await;

        let response = get(router.clone(), "/api/proxy/externals?limit=2&offset=0").await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(page["total"], 3);
        assert_eq!(page["items"].as_array().unwrap().len(), 2);

        let response = get(router.clone(), "/api/proxy/externals?q=npmjs").await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(page["total"], 1);
        assert_eq!(
            page["items"][0]["url"],
            "https://registry.npmjs.org/left-pad/-/left-pad-1.0.0.tgz"
        );

        let response = get(router, "/api/proxy/externals?q=nothing-matches").await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(page["total"], 0);
        assert!(page["items"].as_array().unwrap().is_empty());
    }

    fn build_with_metadata(entries: &[(&str, &str)]) -> BuildListItem {
        BuildListItem {
            metadata: entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn build_filters_match_exact_metadata() {
        let build = build_with_metadata(&[
            ("BRANCH_NAME", "xangcastle/ci-webpack-strategy"),
            ("PR_NUMBER", "1705"),
        ]);

        assert!(matches_build_filters(
            &build,
            Some("xangcastle/ci-webpack-strategy"),
            Some("1705")
        ));
        assert!(!matches_build_filters(&build, Some("main"), None));
        assert!(!matches_build_filters(
            &build,
            Some("xangcastle/ci-webpack-strategy"),
            Some("1")
        ));
        assert!(matches_build_filters(&build, None, None));
    }

    #[test]
    fn build_filters_reject_summaries_without_metadata() {
        let build = build_with_metadata(&[]);
        assert!(!matches_build_filters(&build, Some("main"), None));
        assert!(!matches_build_filters(&build, None, Some("1705")));
        assert!(matches_build_filters(&build, None, None));
    }

    #[tokio::test]
    async fn sandboxes_are_not_implemented_without_a_pod_template() {
        let router = api_with_workers(None).await;
        let listing = get(router.clone(), "/api/sandboxes").await;
        assert_eq!(listing.status(), StatusCode::NOT_IMPLEMENTED);
        let one = get(router, "/api/sandboxes/ferris-sandbox-abcde").await;
        assert_eq!(one.status(), StatusCode::NOT_IMPLEMENTED);
    }

    async fn api_with_sandboxes(dir: &std::path::Path, open: bool) -> (Router, Arc<Sandboxes>) {
        let (sandboxes, _) = rbe_sandbox_fake::sandboxes(dir, 8, open).await;
        let sandboxes = Arc::new(sandboxes);
        let storage = BesStorage::new(BesConfig {
            data_dir: dir.join("bes"),
            max_retention_days: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let router = BesApi::new(storage, BesConfig::default())
            .with_sandboxes(sandboxes.clone())
            .router();
        (router, sandboxes)
    }

    async fn sandbox_ids_seen_by(router: Router, principal: Principal) -> Vec<String> {
        let mut request = axum::http::Request::builder()
            .uri("/api/sandboxes")
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(principal);
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let listed: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        listed
            .iter()
            .map(|s| s["owner"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_sandbox_caller_lists_its_own_sandboxes_and_an_operator_everyone_s() {
        let dir = tempfile::tempdir().unwrap();
        let (router, sandboxes) = api_with_sandboxes(dir.path(), false).await;
        let request = rbe_sandbox_fake::request("run-a");
        sandboxes.create(&request, "keycloak:alice").await.unwrap();
        sandboxes.create(&request, "keycloak:bob").await.unwrap();
        let caller = |name: &str, membership: Membership| Principal {
            role: rbe_core::principal::Role::Developer,
            name: name.to_string(),
            membership,
            sandboxes: true,
        };

        let alice = sandbox_ids_seen_by(
            router.clone(),
            caller("keycloak:alice", Membership::Unscoped),
        )
        .await;
        assert_eq!(alice, vec!["keycloak:alice"]);
        let mut operator =
            sandbox_ids_seen_by(router, caller("keycloak:ops", Membership::Operator)).await;
        operator.sort();
        assert_eq!(operator, vec!["keycloak:alice", "keycloak:bob"]);
    }

    #[tokio::test]
    async fn an_invalid_run_id_is_refused_instead_of_listing_every_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let (router, _) = api_with_sandboxes(dir.path(), true).await;
        let refused = get(router.clone(), "/api/sandboxes?run_id=a%20b").await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let empty = get(router.clone(), "/api/sandboxes?run_id=").await;
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            get(router, "/api/sandboxes?run_id=run-a").await.status(),
            StatusCode::OK
        );
    }
}
