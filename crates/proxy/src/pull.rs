//! Orchestration of the pull-through path.
//!
//! Ties the index, the store, the upstream fetcher and request coalescing
//! together. This is the only module that knows the full lifecycle of a cached
//! artifact, and it is shared verbatim by the HTTP `/proxy/` routes and the
//! Remote Asset gRPC service so both see the same cache and the same coalescing.

use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use reqwest::header::HeaderMap;
use tokio::fs::File;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::artifact::Ecosystem;
use crate::classifier::{self, AssetClass};
use crate::config::ProxyConfig;
use crate::error::{ProxyError, ProxyResult};
use crate::fetcher::Fetcher;
use crate::index::{build_meta, Lookup, ProxyEntrySnapshot, ProxyIndex};
use crate::singleflight::{self, Flight, FlightGuard, SingleFlight};
use crate::store::{BlobMeta, FinishedBlob, ProxyStore};
use rbe_core::page::Page;
use rbe_metrics::Metrics;

/// Channel depth for the live tee to the client. Bounded so a stalled client
/// applies backpressure instead of letting chunks pile up in memory.
const CLIENT_CHANNEL_DEPTH: usize = 16;

/// How an artifact is being delivered to the caller.
pub enum Served {
    /// The artifact is cached; read it straight off the PVC.
    FromDisk {
        meta: Arc<BlobMeta>,
        file: File,
        /// The request waited on another request's fetch of the same URL.
        coalesced: bool,
    },
    /// A cold fetch is under way; chunks are relayed as they arrive.
    Live {
        content_type: Option<String>,
        content_length: Option<u64>,
        chunks: mpsc::Receiver<ProxyResult<Bytes>>,
    },
}

/// A [`AssetClass::Volatile`] asset fetched for one caller: its own temporary
/// file, which no other fetch of the same URL writes to, deleted on drop. An
/// open handle keeps reading it after that, and a hardlink keeps it whole.
pub struct VolatileBlob {
    pub meta: Arc<BlobMeta>,
    finished: FinishedBlob,
}

impl VolatileBlob {
    /// The file holding this caller's copy.
    pub fn path(&self) -> &Path {
        self.finished.path()
    }
}

impl Drop for VolatileBlob {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.finished.path());
    }
}

/// The pull-through cache: index, on-disk store, upstream fetcher and
/// per-URL request coalescing behind one entry point per front door.
pub struct PullThroughCache {
    config: ProxyConfig,
    store: ProxyStore,
    index: Arc<ProxyIndex>,
    fetcher: Fetcher,
    flights: SingleFlight,
    metrics: Arc<Metrics>,
}

impl PullThroughCache {
    pub async fn new(config: ProxyConfig, metrics: Arc<Metrics>) -> ProxyResult<Arc<Self>> {
        let store = ProxyStore::new(&config).await?;
        let index = Arc::new(ProxyIndex::new(&config, store.clone()));
        let fetcher = Fetcher::new(&config)?;

        Ok(Arc::new(Self {
            config,
            store,
            index,
            fetcher,
            flights: SingleFlight::new(),
            metrics,
        }))
    }

    pub fn config(&self) -> &ProxyConfig {
        &self.config
    }

    pub fn index(&self) -> &Arc<ProxyIndex> {
        &self.index
    }

    /// Fold pending download deltas into the sidecars.
    pub async fn flush_downloads(&self) {
        self.index.flush_downloads().await;
    }

    /// Every cached artifact with its download count, most downloaded first.
    pub async fn list_externals(&self) -> Vec<ProxyEntrySnapshot> {
        self.index.snapshot().await
    }

    /// One page of [`Self::list_externals`]: the artifacts whose URL or
    /// package name contains `query` (case-insensitive) and, when given, that
    /// belong to `ecosystem`, in `sort` order. `limit` is clamped to
    /// `1..=MAX_PAGE_SIZE`. The per-ecosystem totals cover every artifact
    /// matching `query`, whatever the ecosystem filter, so a client can show
    /// them as the filter's options.
    ///
    /// The index is entirely in memory, so filtering the full snapshot per
    /// call is cheap even at tens of thousands of entries; the page bounds
    /// the response size, not the server-side work.
    pub async fn list_externals_page(
        &self,
        limit: usize,
        offset: usize,
        query: &str,
        ecosystem: Option<Ecosystem>,
        sort: ExternalsSort,
    ) -> ExternalsPage {
        let needle = query.to_lowercase();
        let matching: Vec<ProxyEntrySnapshot> = self
            .list_externals()
            .await
            .into_iter()
            .filter(|e| {
                needle.is_empty()
                    || e.url.to_lowercase().contains(&needle)
                    || e.artifact
                        .name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&needle))
            })
            .collect();
        let ecosystems = ecosystem_totals(&matching);
        let mut items: Vec<ProxyEntrySnapshot> = matching
            .into_iter()
            .filter(|e| ecosystem.is_none_or(|wanted| e.artifact.ecosystem == wanted))
            .collect();
        sort.apply(&mut items);
        ExternalsPage {
            page: Page::slice(items, limit, offset),
            ecosystems,
        }
    }

    /// Rebuild the in-memory index from the PVC and publish the disk metrics.
    /// See [`ProxyIndex::warm_up`].
    pub async fn warm_up(&self) -> ProxyResult<()> {
        self.index.warm_up().await?;
        self.publish_disk_metrics().await;
        Ok(())
    }

    /// Fetch `url`, serving from cache when possible.
    ///
    /// Concurrent requests for the same uncached URL share one upstream
    /// fetch: the first becomes the leader and streams live, the rest wait
    /// for its commit and read the blob from disk. Only the leader counts as
    /// a cache miss, so a herd of requests that costs one upstream fetch
    /// reports one miss and the rest as coalesced.
    pub async fn get(self: &Arc<Self>, url: &str) -> ProxyResult<Served> {
        let class = classifier::classify(url);
        if class == AssetClass::Volatile {
            let blob = self.fetch_volatile(url, &HeaderMap::new()).await?;
            let file = File::open(blob.path()).await?;
            return Ok(Served::FromDisk {
                meta: blob.meta.clone(),
                file,
                coalesced: false,
            });
        }
        let key = ProxyStore::cache_key(url);

        let stale = match self.index.get(&key).await {
            Lookup::Fresh(meta) => {
                if let Some(served) = self.serve_from_disk(&key, class, meta, false).await {
                    return Ok(served);
                }
                None
            }
            Lookup::Stale(meta) => Some(meta),
            Lookup::Miss => None,
        };

        match self.flights.begin(&key) {
            Flight::Leader(guard) => {
                self.metrics.record_proxy_miss(class.as_str());
                self.lead_fetch(url, class, key, guard, stale).await
            }
            Flight::Follower(rx) => {
                self.metrics.record_proxy_coalesced();
                let meta = singleflight::wait(rx)
                    .await
                    .map_err(|e| ProxyError::Storage(e.to_string()))?;
                self.index.record_download(&key);
                self.open_committed(&key, meta, true).await
            }
        }
    }

    /// Resolve `url` to cached metadata without streaming it anywhere.
    ///
    /// This is the Remote Asset entry point: Bazel wants a digest, not bytes.
    ///
    /// `expected` is the hex SHA-256 the caller pinned, if any. That pin makes
    /// the asset immutable by definition regardless of what its URL looks
    /// like, which matters because plenty of `http_archive` URLs carry no
    /// recognisable extension and would otherwise be re-fetched on the mutable
    /// TTL forever; a stale entry whose digest is the pinned one is served
    /// without asking the origin.
    ///
    /// `scope` keeps the cached blob apart from every other scope and from
    /// the unscoped cache the `/proxy/` routes serve: a caller passes one when
    /// `headers` carry credentials, so a private artifact is never served to
    /// someone who did not present them. See [`ProxyStore::scoped_key`].
    pub async fn resolve(
        self: &Arc<Self>,
        url: &str,
        scope: Option<&str>,
        expected: Option<&str>,
        headers: &HeaderMap,
    ) -> ProxyResult<Arc<BlobMeta>> {
        let key = ProxyStore::scoped_key(url, scope);
        let class = if expected.is_some() {
            AssetClass::Immutable
        } else {
            classifier::classify(url)
        };

        let stale = match self.index.get(&key).await {
            Lookup::Fresh(meta) => {
                if self.store.open_blob(&key).await?.is_some() {
                    self.metrics.record_proxy_hit(class.as_str());
                    self.index.record_download(&key);
                    return Ok(meta);
                }
                self.index.invalidate(&key).await;
                None
            }
            Lookup::Stale(meta) => {
                let pinned = expected.is_some_and(|hex| hex.eq_ignore_ascii_case(&meta.sha256_hex));
                if pinned && self.store.open_blob(&key).await?.is_some() {
                    self.metrics.record_proxy_hit(class.as_str());
                    self.index.record_download(&key);
                    return Ok(meta);
                }
                Some(meta)
            }
            Lookup::Miss => None,
        };

        match self.flights.begin(&key) {
            Flight::Leader(guard) => {
                self.metrics.record_proxy_miss(class.as_str());
                let outcome = match self.fetch_to_disk(url, class, &key, None, headers).await {
                    Err(e) => self.stale_if_origin_failed(&key, stale, e).await,
                    outcome => outcome,
                };
                let meta = self.settle(guard, &key, outcome).await?;
                self.index.record_download(&key);
                Ok(meta)
            }
            Flight::Follower(rx) => {
                self.metrics.record_proxy_coalesced();
                let meta = singleflight::wait(rx)
                    .await
                    .map_err(|e| ProxyError::Storage(e.to_string()))?;
                self.index.record_download(&key);
                Ok(meta)
            }
        }
    }

    /// The stale copy of `key` when the origin failed to answer, or the
    /// error when it answered (a 4xx says the asset is gone or forbidden,
    /// which a copy must not hide) or when there is no copy on disk.
    async fn stale_if_origin_failed(
        &self,
        key: &str,
        stale: Option<Arc<BlobMeta>>,
        error: ProxyError,
    ) -> ProxyResult<Arc<BlobMeta>> {
        let Some(stale) = stale.filter(|meta| {
            origin_failed(&error) && classifier::classify(&meta.url) != AssetClass::Volatile
        }) else {
            return Err(error);
        };
        if self.store.open_blob(key).await?.is_none() {
            return Err(error);
        }
        warn!(key, error = %error, "origin failed; serving the stale copy");
        self.metrics.record_proxy_hit("stale");
        Ok(stale)
    }

    /// Absolute path of a cached blob, for hardlinking into the CAS.
    pub fn blob_path(&self, key: &str) -> std::path::PathBuf {
        self.store.blob_path(key)
    }

    /// Serve the indexed `meta` of `key` from disk.
    ///
    /// An entry that is indexed but missing on disk is invalidated and
    /// reported as a miss, so the caller re-fetches it.
    async fn serve_from_disk(
        self: &Arc<Self>,
        key: &str,
        class: AssetClass,
        meta: Arc<BlobMeta>,
        coalesced: bool,
    ) -> Option<Served> {
        match self.store.open_blob(key).await {
            Ok(Some(file)) => {
                self.metrics.record_proxy_hit(class.as_str());
                self.index.record_download(key);
                Some(Served::FromDisk {
                    meta,
                    file,
                    coalesced,
                })
            }
            Ok(None) => {
                warn!(key, "indexed blob missing on disk, invalidating");
                self.index.invalidate(key).await;
                None
            }
            Err(e) => {
                warn!(key, error = %e, "failed to open cached blob");
                None
            }
        }
    }

    /// The metadata of `url` under `scope` when it is indexed, fresh and on
    /// disk; nothing is fetched. An entry indexed but gone from disk is
    /// invalidated, as [`Self::resolve`] does before it fetches.
    pub async fn cached(
        self: &Arc<Self>,
        url: &str,
        scope: Option<&str>,
    ) -> ProxyResult<Option<Arc<BlobMeta>>> {
        let key = ProxyStore::scoped_key(url, scope);
        let Lookup::Fresh(meta) = self.index.get(&key).await else {
            return Ok(None);
        };
        if self.store.open_blob(&key).await?.is_none() {
            self.index.invalidate(&key).await;
            return Ok(None);
        }
        self.metrics
            .record_proxy_hit(classifier::classify(url).as_str());
        self.index.record_download(&key);
        Ok(Some(meta))
    }

    /// Drive a cold fetch, teeing bytes to the client as they land on disk.
    ///
    /// The upstream handshake completes before this returns, so a 404 or a
    /// DNS failure reaches the client as a real status code rather than as a
    /// stream that dies mid-body. The body is then consumed on its own task:
    /// if the client hangs up the download still runs to completion, and the
    /// cache ends up with a whole file rather than a partial one.
    async fn lead_fetch(
        self: &Arc<Self>,
        url: &str,
        class: AssetClass,
        key: String,
        guard: FlightGuard,
        stale: Option<Arc<BlobMeta>>,
    ) -> ProxyResult<Served> {
        let response = match self.fetcher.get(url, &HeaderMap::new()).await {
            Ok(r) => r,
            Err(e) => match self.stale_if_origin_failed(&key, stale, e).await {
                Ok(meta) => {
                    guard.resolve(meta.clone());
                    return self.open_committed(&key, meta, false).await;
                }
                Err(e) => {
                    guard.fail(e.to_string());
                    return Err(e);
                }
            },
        };

        let content_type = response.content_type.clone();
        let content_length = response.content_length;
        let (tx, rx) = mpsc::channel(CLIENT_CHANNEL_DEPTH);

        let this = self.clone();
        let url = url.to_string();
        self.index.record_download(&key);
        tokio::spawn(async move {
            let outcome = this
                .stream_body(&url, class, &key, response, Some(tx))
                .await;
            let _ = this.settle(guard, &key, outcome).await;
        });

        Ok(Served::Live {
            content_type,
            content_length,
            chunks: rx,
        })
    }

    /// Fetch a [`AssetClass::Volatile`] asset into a file of its own, outside
    /// the cache: never indexed, never coalesced, never served to anyone else.
    pub async fn fetch_volatile(
        &self,
        url: &str,
        headers: &HeaderMap,
    ) -> ProxyResult<VolatileBlob> {
        self.metrics
            .record_proxy_miss(AssetClass::Volatile.as_str());
        let response = self.fetcher.get(url, headers).await?;
        let content_type = response.content_type.clone();
        let etag = response.etag.clone();
        let finished = self.write_body(url, response, None).await?;
        let meta = build_meta(
            url,
            AssetClass::Volatile,
            finished.sha256_hex.clone(),
            finished.size,
            content_type,
            etag,
        );
        Ok(VolatileBlob {
            meta: Arc::new(meta),
            finished,
        })
    }

    /// Fetch and store without a client attached.
    async fn fetch_to_disk(
        self: &Arc<Self>,
        url: &str,
        class: AssetClass,
        key: &str,
        client: Option<mpsc::Sender<ProxyResult<Bytes>>>,
        headers: &HeaderMap,
    ) -> ProxyResult<Arc<BlobMeta>> {
        let response = self.fetcher.get(url, headers).await?;
        self.stream_body(url, class, key, response, client).await
    }

    /// Consume an upstream body, writing to disk and optionally to a client.
    ///
    /// The client is detached the first time a send fails (it hung up); the
    /// disk write always continues. A body larger than the cacheable limit,
    /// or a transport error, aborts the write and is relayed to a still
    /// attached client before being returned.
    async fn stream_body(
        self: &Arc<Self>,
        url: &str,
        class: AssetClass,
        key: &str,
        response: crate::fetcher::UpstreamResponse,
        client: Option<mpsc::Sender<ProxyResult<Bytes>>>,
    ) -> ProxyResult<Arc<BlobMeta>> {
        let content_type = response.content_type.clone();
        let etag = response.etag.clone();
        let finished = self.write_body(url, response, client).await?;
        let meta = build_meta(
            url,
            class,
            finished.sha256_hex.clone(),
            finished.size,
            content_type,
            etag,
        );
        self.store.commit(key, finished, &meta).await?;
        Ok(Arc::new(meta))
    }

    /// Write an upstream body to a temporary file, and to `client` while it
    /// stays attached.
    async fn write_body(
        &self,
        url: &str,
        response: crate::fetcher::UpstreamResponse,
        client: Option<mpsc::Sender<ProxyResult<Bytes>>>,
    ) -> ProxyResult<FinishedBlob> {
        let mut writer = self.store.begin_write().await?;
        let mut body = response.body;
        let mut client_attached = client.is_some();

        while let Some(chunk) = body.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    if let (true, Some(tx)) = (client_attached, client.as_ref()) {
                        let _ = tx.send(Err(ProxyError::Storage(e.to_string()))).await;
                    }
                    return Err(e);
                }
            };

            if writer.size() + chunk.len() as u64 > self.config.max_blob_size_bytes {
                let err = ProxyError::BlobTooLarge {
                    size: writer.size() + chunk.len() as u64,
                };
                if let (true, Some(tx)) = (client_attached, client.as_ref()) {
                    let _ = tx.send(Err(ProxyError::BlobTooLarge { size: 0 })).await;
                }
                return Err(err);
            }

            writer.write_chunk(&chunk).await?;

            if client_attached {
                if let Some(tx) = client.as_ref() {
                    if tx.send(Ok(chunk)).await.is_err() {
                        debug!(url, "client disconnected; continuing download to disk");
                        client_attached = false;
                    }
                }
            }
        }

        let finished = writer.finish().await?;
        self.metrics.record_proxy_upstream_bytes(finished.size);
        Ok(finished)
    }

    /// Publish a fetch outcome to followers and, on success, index the
    /// committed blob.
    async fn settle(
        &self,
        guard: FlightGuard,
        key: &str,
        outcome: ProxyResult<Arc<BlobMeta>>,
    ) -> ProxyResult<Arc<BlobMeta>> {
        match outcome {
            Ok(meta) => {
                self.index.insert(key.to_string(), meta.clone()).await;
                self.publish_disk_metrics().await;
                guard.resolve(meta.clone());
                Ok(meta)
            }
            Err(e) => {
                warn!(key, error = %e, "upstream fetch failed");
                guard.fail(e.to_string());
                Err(e)
            }
        }
    }

    /// Open the blob a leader just committed, for a coalesced follower.
    async fn open_committed(
        &self,
        key: &str,
        meta: Arc<BlobMeta>,
        coalesced: bool,
    ) -> ProxyResult<Served> {
        match self.store.open_blob(key).await? {
            Some(file) => Ok(Served::FromDisk {
                meta,
                file,
                coalesced,
            }),
            None => Err(ProxyError::Storage(
                "leader committed but the blob is gone".into(),
            )),
        }
    }

    async fn publish_disk_metrics(&self) {
        self.metrics
            .record_proxy_disk(self.index.disk_bytes(), self.index.entry_count().await);
    }
}

impl std::fmt::Debug for PullThroughCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PullThroughCache")
            .field("config", &self.config)
            .field("in_flight", &self.flights.len())
            .finish_non_exhaustive()
    }
}

/// Order of an externals listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExternalsSort {
    /// Most served first.
    #[default]
    Downloads,
    /// Heaviest first.
    Size,
    /// Most recently fetched first.
    Newest,
    /// By package name, then version.
    Name,
}

impl ExternalsSort {
    /// The value the API accepts as `sort`; unknown values keep the default.
    pub fn parse(value: &str) -> Self {
        match value {
            "size" => Self::Size,
            "newest" => Self::Newest,
            "name" => Self::Name,
            _ => Self::Downloads,
        }
    }

    fn apply(self, items: &mut [ProxyEntrySnapshot]) {
        match self {
            Self::Downloads => {
                items.sort_by(|a, b| b.downloads.cmp(&a.downloads).then(a.url.cmp(&b.url)))
            }
            Self::Size => items.sort_by(|a, b| b.size.cmp(&a.size).then(a.url.cmp(&b.url))),
            Self::Newest => items.sort_by(|a, b| {
                b.fetched_at_unix
                    .cmp(&a.fetched_at_unix)
                    .then(a.url.cmp(&b.url))
            }),
            Self::Name => items.sort_by(|a, b| {
                a.artifact
                    .name
                    .cmp(&b.artifact.name)
                    .then(a.artifact.version.cmp(&b.artifact.version))
                    .then(a.url.cmp(&b.url))
            }),
        }
    }
}

/// Artifacts, bytes and serves of one ecosystem in the cache.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EcosystemTotal {
    pub ecosystem: Ecosystem,
    pub artifacts: usize,
    pub bytes: u64,
    pub downloads: u64,
    /// When the most recent of its artifacts was fetched, in Unix seconds.
    pub last_fetched_unix: u64,
}

/// A page of externals with the per-ecosystem totals of the whole listing.
#[derive(Debug, serde::Serialize)]
pub struct ExternalsPage {
    #[serde(flatten)]
    pub page: Page<ProxyEntrySnapshot>,
    pub ecosystems: Vec<EcosystemTotal>,
}

/// Per-ecosystem totals, the largest by artifacts first.
fn ecosystem_totals(items: &[ProxyEntrySnapshot]) -> Vec<EcosystemTotal> {
    let mut totals: std::collections::BTreeMap<Ecosystem, EcosystemTotal> =
        std::collections::BTreeMap::new();
    for item in items {
        let total = totals
            .entry(item.artifact.ecosystem)
            .or_insert(EcosystemTotal {
                ecosystem: item.artifact.ecosystem,
                artifacts: 0,
                bytes: 0,
                downloads: 0,
                last_fetched_unix: 0,
            });
        total.artifacts += 1;
        total.bytes += item.size;
        total.downloads += item.downloads;
        total.last_fetched_unix = total.last_fetched_unix.max(item.fetched_at_unix);
    }
    let mut totals: Vec<EcosystemTotal> = totals.into_values().collect();
    totals.sort_by(|a, b| b.artifacts.cmp(&a.artifacts));
    totals
}

/// Whether `error` means the origin did not answer: a status of 500 or more, a
/// transport failure or a timeout. A 4xx is an answer about the asset itself.
fn origin_failed(error: &ProxyError) -> bool {
    match error {
        ProxyError::UpstreamStatus { status, .. } => *status >= 500,
        ProxyError::Upstream { .. } | ProxyError::UpstreamTimeout(_) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProxyConfig;
    use crate::index::Lookup;
    use crate::store::{now_unix, FinishedBlob};
    use axum::{routing::get, Router};
    use std::time::Duration;
    use tempfile::TempDir;

    async fn cache_with_ttl(ttl_secs: u64) -> (TempDir, Arc<PullThroughCache>) {
        let dir = TempDir::new().unwrap();
        let config = ProxyConfig {
            dir: dir.path().to_path_buf(),
            mutable_ttl: Duration::from_secs(ttl_secs),
            upstream_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let cache = PullThroughCache::new(config, Arc::new(Metrics::new()))
            .await
            .unwrap();
        (dir, cache)
    }

    async fn put_stale(cache: &PullThroughCache, url: &str, body: &[u8]) -> Arc<BlobMeta> {
        let key = ProxyStore::cache_key(url);
        let mut w = cache.store.begin_write().await.unwrap();
        w.write_chunk(body).await.unwrap();
        let finished: FinishedBlob = w.finish().await.unwrap();
        let meta = Arc::new(BlobMeta {
            url: url.to_string(),
            size: finished.size,
            sha256_hex: finished.sha256_hex.clone(),
            content_type: None,
            etag: None,
            fetched_at_unix: now_unix().saturating_sub(3600),
            immutable: false,
            downloads: 0,
        });
        cache.store.commit(&key, finished, &meta).await.unwrap();
        cache.index.insert(key, meta.clone()).await;
        meta
    }

    async fn body_of(served: Served) -> Vec<u8> {
        match served {
            Served::FromDisk { mut file, .. } => {
                let mut body = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(&mut file, &mut body)
                    .await
                    .unwrap();
                body
            }
            Served::Live { mut chunks, .. } => {
                let mut body = Vec::new();
                while let Some(chunk) = chunks.recv().await {
                    body.extend_from_slice(&chunk.unwrap());
                }
                body
            }
        }
    }

    /// An origin on a loopback port that answers `status` with `body`.
    async fn origin(status: u16, body: &'static str) -> String {
        let app = Router::new().route(
            "/{*path}",
            get(move || async move { (axum::http::StatusCode::from_u16(status).unwrap(), body) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/index.json")
    }

    /// A registry token service on a loopback port that issues a new token
    /// on every request.
    async fn token_service() -> String {
        let issued = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let app = Router::new().route(
            "/token",
            get(move || {
                let n = issued.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { format!("{{\"token\":\"t{n}\"}}") }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!(
            "http://{addr}/token?scope=repository:library/ubuntu:pull&service=registry.docker.io"
        )
    }

    #[tokio::test]
    async fn every_token_request_reaches_the_token_service_and_nothing_is_cached() {
        let (_d, cache) = cache_with_ttl(86_400).await;
        let url = token_service().await;

        assert_eq!(
            body_of(cache.get(&url).await.unwrap()).await,
            b"{\"token\":\"t0\"}"
        );
        assert_eq!(
            body_of(cache.get(&url).await.unwrap()).await,
            b"{\"token\":\"t1\"}"
        );
        assert!(matches!(
            cache.index.get(&ProxyStore::cache_key(&url)).await,
            Lookup::Miss
        ));
        assert!(!cache.blob_path(&ProxyStore::cache_key(&url)).exists());
    }

    #[tokio::test]
    async fn each_volatile_fetch_owns_its_file_until_it_is_dropped() {
        use sha2::Digest;
        let (_d, cache) = cache_with_ttl(86_400).await;
        let url = token_service().await;

        let first = cache.fetch_volatile(&url, &HeaderMap::new()).await.unwrap();
        let second = cache.fetch_volatile(&url, &HeaderMap::new()).await.unwrap();
        assert_ne!(first.path(), second.path());
        assert_ne!(first.meta.sha256_hex, second.meta.sha256_hex);
        let bytes = std::fs::read(first.path()).unwrap();
        assert_eq!(bytes, b"{\"token\":\"t0\"}");
        assert_eq!(
            hex::encode(sha2::Sha256::digest(&bytes)),
            first.meta.sha256_hex
        );

        let path = first.path().to_path_buf();
        drop(first);
        assert!(!path.exists());
        assert!(second.path().exists());
    }

    #[tokio::test]
    async fn a_cached_token_is_not_served_when_the_token_service_is_down() {
        let (_d, cache) = cache_with_ttl(86_400).await;
        let url = "http://127.0.0.1:1/token?scope=repository:library/ubuntu:pull&service=registry.docker.io";
        put_stale(&cache, url, b"{\"token\":\"expired\"}").await;

        assert!(cache
            .resolve(url, None, None, &HeaderMap::new())
            .await
            .is_err());
        assert!(cache.fetch_volatile(url, &HeaderMap::new()).await.is_err());
        assert!(cache.get(url).await.is_err());
    }

    #[tokio::test]
    async fn a_stale_copy_is_served_when_the_origin_fails() {
        let (_d, cache) = cache_with_ttl(60).await;
        let url = origin(503, "down").await;
        let stale = put_stale(&cache, &url, b"old").await;

        let meta = cache
            .resolve(&url, None, None, &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(meta.sha256_hex, stale.sha256_hex);
        assert_eq!(body_of(cache.get(&url).await.unwrap()).await, b"old");
    }

    #[tokio::test]
    async fn a_stale_copy_is_served_when_the_origin_is_unreachable() {
        let (_d, cache) = cache_with_ttl(60).await;
        let url = "http://127.0.0.1:1/index.json";
        put_stale(&cache, url, b"old").await;

        assert_eq!(body_of(cache.get(url).await.unwrap()).await, b"old");
        assert!(matches!(
            cache.index.get(&ProxyStore::cache_key(url)).await,
            Lookup::Stale(_)
        ));
    }

    #[tokio::test]
    async fn a_stale_copy_does_not_hide_an_origin_answer() {
        let (_d, cache) = cache_with_ttl(60).await;
        let url = origin(404, "gone").await;
        put_stale(&cache, &url, b"old").await;

        let error = cache
            .resolve(&url, None, None, &HeaderMap::new())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ProxyError::UpstreamStatus { status: 404, .. }
        ));
        assert!(cache.get(&url).await.is_err());
    }

    #[tokio::test]
    async fn the_origin_replaces_a_stale_copy_when_it_answers() {
        let (_d, cache) = cache_with_ttl(60).await;
        let url = origin(200, "new").await;
        let stale = put_stale(&cache, &url, b"old").await;

        let meta = cache
            .resolve(&url, None, None, &HeaderMap::new())
            .await
            .unwrap();
        assert_ne!(meta.sha256_hex, stale.sha256_hex);
        assert_eq!(body_of(cache.get(&url).await.unwrap()).await, b"new");
        assert!(matches!(
            cache.index.get(&ProxyStore::cache_key(&url)).await,
            Lookup::Fresh(_)
        ));
    }

    #[tokio::test]
    async fn a_pinned_digest_serves_a_stale_copy_without_the_origin() {
        let (_d, cache) = cache_with_ttl(60).await;
        let url = "http://127.0.0.1:1/yq_linux_arm64";
        let stale = put_stale(&cache, url, b"old").await;

        let meta = cache
            .resolve(
                url,
                None,
                Some(&stale.sha256_hex.to_uppercase()),
                &HeaderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(meta.sha256_hex, stale.sha256_hex);
        let other = "11".repeat(32);
        assert!(cache
            .resolve(url, None, Some(&other), &HeaderMap::new())
            .await
            .is_ok_and(|m| m.sha256_hex == stale.sha256_hex));
    }
}
