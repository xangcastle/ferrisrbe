//! A local disk CAS in front of a durable remote one.
//!
//! Writes reach both tiers before they are acknowledged, so the remote tier
//! holds every blob written since it was enabled and the server can move to
//! an empty disk (another node, another zone) without losing them. Reads
//! are served from disk; a blob only the remote tier holds, because the
//! disk evicted it or started empty, is copied to disk on first read, once
//! however many reads ask for it at the same time. Only the disk evicts:
//! the remote tier's retention is its own lifecycle. [`TieredBackend::backfill`]
//! uploads what the disk holds and the remote tier does not: blobs written
//! before it was enabled, or whose upload failed. [`TieredBackend::refresh`]
//! renews the blobs still in use whose remote copy is getting old, so a
//! lifecycle that expires objects by age only drops unused ones. A blob the
//! disk kept past that, back in use, is renewed or uploaded again before
//! FindMissingBlobs reports it present: otherwise the client would not upload
//! it and a replica without it on disk would find it nowhere.

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use futures::stream::{self, BoxStream, Stream, StreamExt};
use tracing::warn;

use crate::cas::backends::object::SINGLE_PUT_MAX_BYTES;
use crate::cas::backends::DiskBackend;
use crate::cas::{CasBackend, CasError, CasResult, SharedCasBackend};
use rbe_core::types::DigestInfo;
use rbe_metrics::Metrics;

/// [`DiskBackend`] backed by a durable `remote` [`CasBackend`].
pub struct TieredBackend {
    local: Arc<DiskBackend>,
    remote: SharedCasBackend,
    /// One lock per blob being copied from the remote tier: the reads that
    /// arrive while it downloads wait for it instead of downloading again.
    filling: DashMap<DigestInfo, Arc<tokio::sync::Mutex<()>>>,
    metrics: Option<Arc<Metrics>>,
    /// Remote copies older than this are renewed when the remote tier
    /// answers for a blob the disk lacks; `None` leaves them as they are.
    remote_renewal: Option<std::time::Duration>,
}

impl TieredBackend {
    pub fn new(local: Arc<DiskBackend>, remote: SharedCasBackend) -> Self {
        Self {
            local,
            remote,
            filling: DashMap::new(),
            metrics: None,
            remote_renewal: None,
        }
    }

    /// Renews the remote copy of a blob older than `after` whenever the
    /// remote tier reports it present for a blob the disk lacks. The remote
    /// tier expires by age and only blobs on disk are renewed in the
    /// background, so without this FindMissingBlobs could answer present for
    /// a copy about to expire: the client would not upload it and the action
    /// that needs it would find it gone.
    pub fn with_remote_renewal(mut self, after: std::time::Duration) -> Self {
        self.remote_renewal = Some(after);
        self
    }

    /// The blobs of `digests` the remote tier does not store, renewing the
    /// ones it does when [`Self::with_remote_renewal`] asks for it.
    async fn remote_missing(&self, digests: &[DigestInfo]) -> CasResult<Vec<DigestInfo>> {
        match self.remote_renewal {
            Some(after) => {
                let cutoff = chrono::Utc::now()
                    - chrono::Duration::from_std(after).unwrap_or(chrono::Duration::MAX);
                self.remote.find_missing_renewing(digests, cutoff).await
            }
            None => self.remote.find_missing(digests).await,
        }
    }

    /// Whether the remote tier stores `digest`, renewing it when
    /// [`Self::with_remote_renewal`] asks for it: a write skipped because
    /// the remote tier "has" the blob must not leave a copy about to expire.
    async fn remote_holds(&self, digest: &DigestInfo) -> CasResult<bool> {
        let missing = self
            .timed(
                REMOTE,
                "find_missing",
                self.remote_missing(std::slice::from_ref(digest)),
            )
            .await?;
        Ok(missing.is_empty())
    }

    /// Counts in `metrics` the digests each tier answers for
    /// (`rbe_cas_find_missing_blobs_total`): every one the disk lacks costs
    /// a request to the remote tier. Times every operation on each tier
    /// (`rbe_cas_tier_op_seconds`).
    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    async fn timed<T: TierOutcome>(
        &self,
        tier: &'static str,
        op: &'static str,
        work: impl Future<Output = T>,
    ) -> T {
        let Some(metrics) = &self.metrics else {
            return work.await;
        };
        let started = Instant::now();
        let result = work.await;
        metrics.record_cas_tier_op(tier, op, result.outcome(), started.elapsed().as_secs_f64());
        result
    }

    /// Copies a blob only the remote tier holds to disk; whether it is now
    /// on disk.
    async fn fill_local(&self, digest: &DigestInfo) -> CasResult<bool> {
        if self.local.contains(digest).await? {
            return Ok(true);
        }
        let lock = self.filling.entry(*digest).or_default().clone();
        let filled = {
            let _guard = lock.lock().await;
            self.timed(REMOTE, "fill", self.copy_from_remote(digest))
                .await
        };
        self.filling.remove_if(digest, |_, held| {
            Arc::ptr_eq(held, &lock) && Arc::strong_count(held) <= 2
        });
        filled
    }

    async fn copy_from_remote(&self, digest: &DigestInfo) -> CasResult<bool> {
        if self.local.contains(digest).await? {
            return Ok(true);
        }
        let Some(stream) = self.remote.read_stream(digest, 0, None).await? else {
            return Ok(false);
        };
        self.local.write_stream(digest, stream).await?;
        Ok(true)
    }
}

const DISK: &str = "disk";
const REMOTE: &str = "remote";
/// Dormant blobs uploaded again at once before a FindMissingBlobs answer.
const DORMANT_UPLOADS: usize = 8;

/// The `outcome` label of a timed tier operation.
trait TierOutcome {
    fn outcome(&self) -> &'static str;
}

impl TierOutcome for CasResult<()> {
    fn outcome(&self) -> &'static str {
        if self.is_ok() {
            "ok"
        } else {
            "error"
        }
    }
}

impl TierOutcome for CasResult<bool> {
    fn outcome(&self) -> &'static str {
        match self {
            Ok(true) => "ok",
            Ok(false) => "missing",
            Err(_) => "error",
        }
    }
}

impl<T> TierOutcome for Result<Option<T>, CasError> {
    fn outcome(&self) -> &'static str {
        match self {
            Ok(Some(_)) => "ok",
            Ok(None) => "missing",
            Err(_) => "error",
        }
    }
}

impl TierOutcome for CasResult<Vec<DigestInfo>> {
    fn outcome(&self) -> &'static str {
        if self.is_ok() {
            "ok"
        } else {
            "error"
        }
    }
}

impl TierOutcome for CasResult<(Vec<DigestInfo>, Vec<DigestInfo>)> {
    fn outcome(&self) -> &'static str {
        if self.is_ok() {
            "ok"
        } else {
            "error"
        }
    }
}

/// What [`TieredBackend::refresh`] did with one blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// Renewed in place by the remote tier, without moving its bytes; its
    /// lifecycle counts from now.
    Renewed,
    /// Uploaded again from disk, because the remote tier lost it or could
    /// not renew it in place; its lifecycle counts from now.
    Uploaded,
    /// Not used on this disk since the cutoff, or not on it at all: left
    /// to expire.
    Unused,
    /// Left for the next refresh; the error is logged.
    Failed,
}

/// What [`TieredBackend::backfill`] did with one blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillOutcome {
    Uploaded,
    /// Evicted from disk before its turn.
    Evicted,
    /// Left for the next backfill; the error is logged.
    Failed,
}

impl TieredBackend {
    /// Uploads every blob on disk that `stored`, a listing of the remote
    /// tier, lacks, `concurrency` at a time, and reports each one with its
    /// size to `on_blob`. Disk reads do not count as uses, so the sweep
    /// leaves eviction order as it was; uploads are verified against their
    /// digest, so a corrupted blob never reaches the remote tier.
    pub async fn backfill(
        &self,
        stored: &HashSet<DigestInfo>,
        concurrency: usize,
        on_blob: impl Fn(BackfillOutcome, u64),
    ) {
        let missing: Vec<DigestInfo> = self
            .local
            .digests()
            .into_iter()
            .filter(|digest| !stored.contains(digest))
            .collect();
        stream::iter(missing)
            .map(|digest| async move { (self.upload(&digest).await, digest.size.max(0) as u64) })
            .buffer_unordered(concurrency.max(1))
            .for_each(|(outcome, size)| {
                on_blob(outcome, size);
                async {}
            })
            .await;
    }

    /// Uploads again every blob this disk used since `used_since` that
    /// `stored`, a listing of the remote tier, lacks, `concurrency` at a time,
    /// and reports each one with its size to `on_blob`. The remote tier expired
    /// those copies while only this disk kept the blob, so a read served by
    /// the other replica would find it nowhere; [`Self::refresh`] cannot see
    /// them because it walks the remote listing. Blobs nobody used since
    /// `used_since` are left to expire, and disk reads do not count as uses.
    pub async fn reupload_lost(
        &self,
        stored: &HashSet<DigestInfo>,
        used_since: SystemTime,
        concurrency: usize,
        on_blob: impl Fn(BackfillOutcome, u64),
    ) {
        let candidates: Vec<DigestInfo> = self
            .local
            .digests()
            .into_iter()
            .filter(|digest| !stored.contains(digest))
            .collect();
        stream::iter(candidates)
            .map(|digest| async move {
                let used = self
                    .local
                    .last_used(&digest)
                    .await
                    .is_some_and(|used| used >= used_since);
                let outcome = if used {
                    Some(self.upload(&digest).await)
                } else {
                    None
                };
                (outcome, digest.size.max(0) as u64)
            })
            .buffer_unordered(concurrency.max(1))
            .for_each(|(outcome, size)| {
                if let Some(outcome) = outcome {
                    on_blob(outcome, size);
                }
                async {}
            })
            .await;
    }

    /// Renews every blob of `stale`, remote copies older than the
    /// remote tier's lifecycle should reach, that this disk used since
    /// `used_since`, `concurrency` at a time, and reports each one with its
    /// size to `on_blob`. The remote tier expires objects by age and never
    /// sees reads, since the disk serves them; this keeps the blobs builds
    /// still use from expiring there. Disk reads do not count as uses.
    pub async fn refresh(
        &self,
        stale: impl Stream<Item = DigestInfo>,
        used_since: SystemTime,
        concurrency: usize,
        on_blob: impl Fn(RefreshOutcome, u64),
    ) {
        stale
            .map(|digest| async move {
                let used = self
                    .local
                    .last_used(&digest)
                    .await
                    .is_some_and(|used| used >= used_since);
                let outcome = if used {
                    self.renew_remote(&digest).await
                } else {
                    RefreshOutcome::Unused
                };
                (outcome, digest.size.max(0) as u64)
            })
            .buffer_unordered(concurrency.max(1))
            .for_each(|(outcome, size)| {
                on_blob(outcome, size);
                async {}
            })
            .await;
    }

    /// Makes a blob that only the disk holds durable in the remote tier, as
    /// a write through this backend would have: for blobs that reach the
    /// disk without passing through it, like the artifacts Remote Asset
    /// links in from the download proxy. Another replica can then serve
    /// the blob.
    pub async fn publish(&self, digest: &DigestInfo) -> CasResult<()> {
        if self.remote_holds(digest).await? {
            return Ok(());
        }
        let Some(stream) = self.local.read_stream_untracked(digest).await? else {
            return Err(CasError::NotFound(digest.hash_to_string()));
        };
        self.timed(REMOTE, "upload", self.remote.write_stream(digest, stream))
            .await
    }

    /// Renews the remote copy of a blob in use in place; uploads it again
    /// from disk when the remote tier lost it or cannot renew it (S3 copies
    /// at most 5 GB in one request).
    async fn renew_remote(&self, digest: &DigestInfo) -> RefreshOutcome {
        match self.timed(REMOTE, "renew", self.remote.renew(digest)).await {
            Ok(true) => return RefreshOutcome::Renewed,
            Ok(false) => {}
            Err(e) => warn!("Refresh of {} could not renew it in place: {}", digest, e),
        }
        match self.upload(digest).await {
            BackfillOutcome::Uploaded => RefreshOutcome::Uploaded,
            BackfillOutcome::Evicted => RefreshOutcome::Unused,
            BackfillOutcome::Failed => RefreshOutcome::Failed,
        }
    }

    /// Makes the remote copies of dormant blobs current before they are
    /// reported present, so a replica without them on disk can read them:
    /// renews the ones the remote tier still stores and uploads the rest from
    /// disk. Returns those that could not be uploaded, for the client to
    /// upload.
    async fn revive(&self, dormant: &[DigestInfo]) -> CasResult<Vec<DigestInfo>> {
        let lost = self
            .timed(REMOTE, "find_missing", self.remote_missing(dormant))
            .await?;
        if let Some(metrics) = &self.metrics {
            metrics.record_cas_find_missing(
                "dormant",
                (dormant.len() - lost.len()) as u64,
                lost.len() as u64,
            );
        }
        let failed = stream::iter(lost)
            .map(|digest| async move { (digest, self.upload(&digest).await) })
            .buffer_unordered(DORMANT_UPLOADS)
            .filter_map(|(digest, outcome)| {
                std::future::ready((outcome != BackfillOutcome::Uploaded).then_some(digest))
            })
            .collect()
            .await;
        Ok(failed)
    }

    async fn upload(&self, digest: &DigestInfo) -> BackfillOutcome {
        let stream = match self.local.read_stream_untracked(digest).await {
            Ok(Some(stream)) => stream,
            Ok(None) => return BackfillOutcome::Evicted,
            Err(e) => {
                warn!("Backfill of {} could not read it from disk: {}", digest, e);
                return BackfillOutcome::Failed;
            }
        };
        match self
            .timed(REMOTE, "upload", self.remote.write_stream(digest, stream))
            .await
        {
            Ok(()) => BackfillOutcome::Uploaded,
            Err(e) => {
                warn!("Backfill of {} failed: {}", digest, e);
                BackfillOutcome::Failed
            }
        }
    }
}

#[async_trait]
impl CasBackend for TieredBackend {
    async fn contains(&self, digest: &DigestInfo) -> CasResult<bool> {
        if self
            .timed(DISK, "contains", self.local.contains(digest))
            .await?
        {
            return Ok(true);
        }
        self.timed(REMOTE, "contains", async {
            Ok(self
                .remote_missing(std::slice::from_ref(digest))
                .await?
                .is_empty())
        })
        .await
    }

    async fn read(&self, digest: &DigestInfo) -> CasResult<Option<Bytes>> {
        if let Some(data) = self.timed(DISK, "read", self.local.read(digest)).await? {
            return Ok(Some(data));
        }
        if !self.fill_local(digest).await? {
            return Ok(None);
        }
        self.local.read(digest).await
    }

    async fn read_stream(
        &self,
        digest: &DigestInfo,
        offset: usize,
        limit: Option<usize>,
    ) -> CasResult<Option<BoxStream<'static, CasResult<Bytes>>>> {
        if !self.fill_local(digest).await? {
            return Ok(None);
        }
        self.timed(
            DISK,
            "read_stream",
            self.local.read_stream(digest, offset, limit),
        )
        .await
    }

    async fn write(&self, digest: &DigestInfo, data: Bytes) -> CasResult<()> {
        let (local, remote) = tokio::join!(
            self.timed(DISK, "write", self.local.write(digest, data.clone())),
            self.timed(REMOTE, "write", self.remote.write(digest, data))
        );
        local.and(remote)
    }

    /// Verified onto disk first, then uploaded from there: the client's
    /// stream is read once. A blob large enough for a multipart upload is
    /// not uploaded again if the remote tier already holds it.
    async fn write_stream(
        &self,
        digest: &DigestInfo,
        stream: BoxStream<'static, CasResult<Bytes>>,
    ) -> CasResult<()> {
        self.timed(
            DISK,
            "write_stream",
            self.local.write_stream(digest, stream),
        )
        .await?;
        if digest.size > SINGLE_PUT_MAX_BYTES && self.remote_holds(digest).await? {
            return Ok(());
        }
        let Some(stored) = self.local.read_stream(digest, 0, None).await? else {
            return Err(CasError::NotFound(digest.hash_to_string()));
        };
        self.timed(
            REMOTE,
            "write_stream",
            self.remote.write_stream(digest, stored),
        )
        .await
    }

    async fn find_missing(&self, digests: &[DigestInfo]) -> CasResult<Vec<DigestInfo>> {
        let dormant_before = self.remote_renewal.map(|after| SystemTime::now() - after);
        let (not_local, dormant) = self
            .timed(
                DISK,
                "find_missing",
                self.local.find_missing_and_dormant(digests, dormant_before),
            )
            .await?;
        if let Some(metrics) = &self.metrics {
            metrics.record_cas_find_missing(
                "disk",
                (digests.len() - not_local.len()) as u64,
                not_local.len() as u64,
            );
        }
        let mut missing = Vec::new();
        if !not_local.is_empty() {
            missing = self
                .timed(REMOTE, "find_missing", self.remote_missing(&not_local))
                .await?;
            if let Some(metrics) = &self.metrics {
                metrics.record_cas_find_missing(
                    "remote",
                    (not_local.len() - missing.len()) as u64,
                    missing.len() as u64,
                );
            }
        }
        if !dormant.is_empty() {
            missing.extend(self.revive(&dormant).await?);
        }
        Ok(missing)
    }

    async fn delete(&self, digest: &DigestInfo) -> CasResult<()> {
        let (local, remote) = tokio::join!(self.local.delete(digest), self.remote.delete(digest));
        local.and(remote)
    }

    async fn count_entries(&self) -> u64 {
        self.local.count_entries().await
    }

    fn size_bytes(&self) -> u64 {
        self.local.size_bytes()
    }

    async fn local_path(&self, digest: &DigestInfo) -> CasResult<Option<PathBuf>> {
        if !self.fill_local(digest).await? {
            return Ok(None);
        }
        self.local.local_path(digest).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cas::backends::ObjectStoreBackend;
    use futures::{StreamExt, TryStreamExt};
    use object_store::memory::InMemory;

    /// The remote tier with its calls counted, and reads slowed down so
    /// that concurrent ones overlap.
    struct Counted {
        inner: ObjectStoreBackend,
        reads: std::sync::atomic::AtomicUsize,
        uploads: std::sync::atomic::AtomicUsize,
        renewals: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl CasBackend for Counted {
        async fn contains(&self, digest: &DigestInfo) -> CasResult<bool> {
            self.inner.contains(digest).await
        }
        async fn read(&self, digest: &DigestInfo) -> CasResult<Option<Bytes>> {
            self.inner.read(digest).await
        }
        async fn read_stream(
            &self,
            digest: &DigestInfo,
            offset: usize,
            limit: Option<usize>,
        ) -> CasResult<Option<BoxStream<'static, CasResult<Bytes>>>> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            self.inner.read_stream(digest, offset, limit).await
        }
        async fn write(&self, digest: &DigestInfo, data: Bytes) -> CasResult<()> {
            self.inner.write(digest, data).await
        }
        async fn write_stream(
            &self,
            digest: &DigestInfo,
            stream: BoxStream<'static, CasResult<Bytes>>,
        ) -> CasResult<()> {
            self.uploads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.write_stream(digest, stream).await
        }
        async fn delete(&self, digest: &DigestInfo) -> CasResult<()> {
            self.inner.delete(digest).await
        }
        async fn renew(&self, digest: &DigestInfo) -> CasResult<bool> {
            self.renewals
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.renew(digest).await
        }
        async fn local_path(&self, digest: &DigestInfo) -> CasResult<Option<PathBuf>> {
            self.inner.local_path(digest).await
        }
    }

    async fn counted_tiers(dir: &std::path::Path) -> (Arc<Counted>, Arc<TieredBackend>) {
        let local = Arc::new(DiskBackend::new(dir).await.unwrap().without_fsync());
        local.warm_up().await.unwrap();
        let remote = Arc::new(Counted {
            inner: ObjectStoreBackend::new(Arc::new(InMemory::new()), ""),
            reads: Default::default(),
            uploads: Default::default(),
            renewals: Default::default(),
        });
        let tiered = Arc::new(TieredBackend::new(local, remote.clone()));
        (remote, tiered)
    }

    #[tokio::test]
    async fn concurrent_reads_of_a_remote_only_blob_download_it_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let (remote, cas) = counted_tiers(temp.path()).await;
        let data = Bytes::from(vec![7u8; 64 * 1024]);
        let digest = DigestInfo::from_bytes(&data);
        remote.write(&digest, data.clone()).await.unwrap();

        let reads: Vec<_> = (0..16)
            .map(|_| {
                let cas = cas.clone();
                tokio::spawn(async move { cas.read(&digest).await })
            })
            .collect();
        for read in reads {
            assert_eq!(read.await.unwrap().unwrap().unwrap(), data);
        }
        assert_eq!(remote.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(cas.filling.is_empty());
    }

    #[tokio::test]
    async fn a_large_blob_the_remote_tier_holds_is_not_uploaded_again() {
        let temp = tempfile::TempDir::new().unwrap();
        let (remote, cas) = counted_tiers(temp.path()).await;
        let data = Bytes::from(vec![3u8; SINGLE_PUT_MAX_BYTES as usize + 1]);
        let digest = DigestInfo::from_bytes(&data);
        for _ in 0..2 {
            cas.write_stream(&digest, futures::stream::iter([Ok(data.clone())]).boxed())
                .await
                .unwrap();
        }
        assert_eq!(remote.uploads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn publish_uploads_a_disk_only_blob_once() {
        let temp = tempfile::TempDir::new().unwrap();
        let (remote, cas) = counted_tiers(temp.path()).await;
        let data = Bytes::from_static(b"linked in by remote asset");
        let digest = DigestInfo::from_bytes(&data);
        cas.local.write(&digest, data.clone()).await.unwrap();
        assert!(!remote.contains(&digest).await.unwrap());

        cas.publish(&digest).await.unwrap();
        cas.publish(&digest).await.unwrap();
        assert_eq!(remote.read(&digest).await.unwrap(), Some(data));
        assert_eq!(
            remote.uploads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a blob already in the remote tier is not uploaded again"
        );

        let missing = DigestInfo::from_bytes(b"neither tier");
        assert!(cas.publish(&missing).await.is_err());
    }

    #[tokio::test]
    async fn backfill_uploads_what_the_remote_tier_lacks_and_keeps_eviction_order() {
        let temp = tempfile::TempDir::new().unwrap();
        let local = Arc::new(
            DiskBackend::with_max_size_bytes(temp.path(), 30)
                .await
                .unwrap()
                .without_fsync(),
        );
        local.warm_up().await.unwrap();
        let store = Arc::new(InMemory::new());
        let listing = ObjectStoreBackend::new(store.clone(), "ci");
        let remote = Arc::new(Counted {
            inner: ObjectStoreBackend::new(store, "ci"),
            reads: Default::default(),
            uploads: Default::default(),
            renewals: Default::default(),
        });
        let cas = TieredBackend::new(local.clone(), remote.clone());

        let blob = |byte: u8| Bytes::from(vec![byte; 10]);
        let (oldest, older, durable) = (blob(1), blob(2), blob(3));
        let digest = |data: &Bytes| DigestInfo::from_bytes(data);
        local.write(&digest(&oldest), oldest.clone()).await.unwrap();
        local.write(&digest(&older), older.clone()).await.unwrap();
        cas.write(&digest(&durable), durable.clone()).await.unwrap();

        let stored = listing.stored_digests().await.unwrap();
        assert_eq!(stored, HashSet::from([digest(&durable)]));
        let outcomes = std::sync::Mutex::new(Vec::new());
        cas.backfill(&stored, 4, |outcome, size| {
            outcomes.lock().unwrap().push((outcome, size))
        })
        .await;
        assert_eq!(
            outcomes.into_inner().unwrap(),
            vec![
                (BackfillOutcome::Uploaded, 10),
                (BackfillOutcome::Uploaded, 10)
            ]
        );
        assert_eq!(remote.uploads.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(listing.stored_digests().await.unwrap().len(), 3);

        local.write(&digest(&blob(4)), blob(4)).await.unwrap();
        assert!(!local.contains(&digest(&oldest)).await.unwrap());
        assert!(local.contains(&digest(&older)).await.unwrap());
    }

    #[tokio::test]
    async fn a_blob_evicted_before_its_turn_is_skipped() {
        let temp = tempfile::TempDir::new().unwrap();
        let (local, _remote, cas) = tiers(temp.path()).await;
        let data = Bytes::from_static(b"gone before the backfill reached it");
        let digest = DigestInfo::from_bytes(&data);
        local.write(&digest, data).await.unwrap();
        std::fs::remove_file(local.local_path(&digest).await.unwrap().unwrap()).unwrap();

        let outcomes = std::sync::Mutex::new(Vec::new());
        cas.backfill(&HashSet::new(), 1, |outcome, _| {
            outcomes.lock().unwrap().push(outcome)
        })
        .await;
        assert_eq!(
            outcomes.into_inner().unwrap(),
            vec![BackfillOutcome::Evicted]
        );
    }

    #[tokio::test]
    async fn refresh_renews_in_place_the_old_blobs_the_disk_still_uses() {
        let temp = tempfile::TempDir::new().unwrap();
        let local = Arc::new(DiskBackend::new(temp.path()).await.unwrap().without_fsync());
        local.warm_up().await.unwrap();
        let store = Arc::new(InMemory::new());
        let listing = ObjectStoreBackend::new(store.clone(), "ci");
        let remote = Arc::new(Counted {
            inner: ObjectStoreBackend::new(store, "ci"),
            reads: Default::default(),
            uploads: Default::default(),
            renewals: Default::default(),
        });
        let cas = TieredBackend::new(local.clone(), remote.clone());

        let blob =
            |text: &'static str| (DigestInfo::from_bytes(text.as_bytes()), Bytes::from(text));
        let (used, idle, gone, lost) = (blob("used"), blob("idle"), blob("gone"), blob("lost"));
        for (digest, data) in [&used, &idle, &gone, &lost] {
            cas.write(digest, data.clone()).await.unwrap();
        }
        let month_ago = SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(local.local_path(&idle.0).await.unwrap().unwrap())
            .unwrap()
            .set_modified(month_ago)
            .unwrap();
        std::fs::remove_file(local.local_path(&gone.0).await.unwrap().unwrap()).unwrap();

        let not_yet_old = chrono::Utc::now() - chrono::Duration::hours(1);
        assert_eq!(listing.stored_before(not_yet_old).count().await, 0);

        let stale: Vec<DigestInfo> = listing
            .stored_before(chrono::Utc::now() + chrono::Duration::seconds(1))
            .try_collect()
            .await
            .unwrap();
        assert_eq!(stale.len(), 4);
        remote.inner.delete(&lost.0).await.unwrap();
        let uploads_before = remote.uploads.load(std::sync::atomic::Ordering::SeqCst);
        let used_since = SystemTime::now() - std::time::Duration::from_secs(20 * 24 * 60 * 60);
        let outcomes = std::sync::Mutex::new(Vec::new());
        cas.refresh(
            futures::stream::iter(stale),
            used_since,
            2,
            |outcome, size| outcomes.lock().unwrap().push((outcome, size)),
        )
        .await;

        let outcomes = outcomes.into_inner().unwrap();
        let count = |wanted| outcomes.iter().filter(|(o, _)| *o == wanted).count();
        assert_eq!(count(RefreshOutcome::Unused), 2);
        assert!(outcomes.contains(&(RefreshOutcome::Renewed, used.1.len() as u64)));
        assert!(outcomes.contains(&(RefreshOutcome::Uploaded, lost.1.len() as u64)));
        assert_eq!(
            remote.renewals.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "only the blobs in use are renewed"
        );
        assert_eq!(
            remote.uploads.load(std::sync::atomic::Ordering::SeqCst),
            uploads_before + 1,
            "only the blob S3 lost is uploaded again"
        );
        assert!(remote.contains(&lost.0).await.unwrap());
    }

    #[tokio::test]
    async fn every_tier_operation_is_timed_with_its_outcome() {
        let temp = tempfile::TempDir::new().unwrap();
        let (local, remote, _) = tiers(temp.path()).await;
        let metrics = Arc::new(Metrics::new());
        let cas = TieredBackend::new(local.clone(), remote.clone()).with_metrics(metrics.clone());
        let stored = Bytes::from_static(b"written through both tiers");
        let stored_digest = DigestInfo::from_bytes(&stored);
        cas.write(&stored_digest, stored).await.unwrap();
        let remote_only = Bytes::from_static(b"only in the remote tier");
        let remote_only_digest = DigestInfo::from_bytes(&remote_only);
        remote
            .write(&remote_only_digest, remote_only)
            .await
            .unwrap();

        assert!(cas.read(&remote_only_digest).await.unwrap().is_some());
        assert!(!cas
            .contains(&DigestInfo::from_bytes(b"nowhere"))
            .await
            .unwrap());

        let exported = metrics.gather();
        let count = |labels: &str| {
            exported
                .lines()
                .find(|line| {
                    line.starts_with(&format!("rbe_cas_tier_op_seconds_count{{{labels}}}"))
                })
                .and_then(|line| line.rsplit(' ').next())
                .unwrap_or("0")
                .to_string()
        };
        assert_eq!(count(r#"op="write",outcome="ok",tier="disk""#), "1");
        assert_eq!(count(r#"op="write",outcome="ok",tier="remote""#), "1");
        assert_eq!(count(r#"op="read",outcome="missing",tier="disk""#), "1");
        assert_eq!(count(r#"op="fill",outcome="ok",tier="remote""#), "1");
        assert_eq!(
            count(r#"op="contains",outcome="missing",tier="remote""#),
            "1"
        );
    }

    async fn tiers(dir: &std::path::Path) -> (Arc<DiskBackend>, SharedCasBackend, TieredBackend) {
        let local = Arc::new(DiskBackend::new(dir).await.unwrap().without_fsync());
        local.warm_up().await.unwrap();
        let remote: SharedCasBackend =
            Arc::new(ObjectStoreBackend::new(Arc::new(InMemory::new()), ""));
        let tiered = TieredBackend::new(local.clone(), remote.clone());
        (local, remote, tiered)
    }

    #[tokio::test]
    async fn a_write_skipped_because_the_remote_tier_holds_the_blob_renews_it() {
        use object_store::ObjectStore as _;
        let temp = tempfile::TempDir::new().unwrap();
        let local = Arc::new(DiskBackend::new(temp.path()).await.unwrap().without_fsync());
        local.warm_up().await.unwrap();
        let store = Arc::new(InMemory::new());
        let remote: SharedCasBackend = Arc::new(ObjectStoreBackend::new(store.clone(), ""));
        let cas = TieredBackend::new(local.clone(), remote.clone())
            .with_remote_renewal(std::time::Duration::ZERO);
        let large = Bytes::from(vec![5u8; SINGLE_PUT_MAX_BYTES as usize + 1]);
        let linked = Bytes::from_static(b"linked in by remote asset, old copy in S3");
        let path = |digest: &DigestInfo| {
            object_store::path::Path::from(format!("cas/{}", digest.hash_to_string()))
        };
        for data in [&large, &linked] {
            let digest = DigestInfo::from_bytes(data);
            remote.write(&digest, data.clone()).await.unwrap();
            let uploaded = store.head(&path(&digest)).await.unwrap().last_modified;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            if data.len() > SINGLE_PUT_MAX_BYTES as usize {
                cas.write_stream(&digest, futures::stream::iter([Ok(data.clone())]).boxed())
                    .await
                    .unwrap();
            } else {
                local.write(&digest, data.clone()).await.unwrap();
                cas.publish(&digest).await.unwrap();
            }
            assert!(
                store.head(&path(&digest)).await.unwrap().last_modified > uploaded,
                "the remote copy of a {}-byte blob was left to expire",
                data.len()
            );
        }
    }

    #[tokio::test]
    async fn a_dormant_blob_is_made_durable_again_before_it_is_reported_present() {
        use object_store::ObjectStore as _;
        let temp = tempfile::TempDir::new().unwrap();
        let local = Arc::new(DiskBackend::new(temp.path()).await.unwrap().without_fsync());
        local.warm_up().await.unwrap();
        let store = Arc::new(InMemory::new());
        let remote: SharedCasBackend = Arc::new(ObjectStoreBackend::new(store.clone(), ""));
        let path = |digest: &DigestInfo| {
            object_store::path::Path::from(format!("cas/{}", digest.hash_to_string()))
        };
        let on_disk = |data: &'static [u8], idle: std::time::Duration| {
            let local = local.clone();
            async move {
                let digest = DigestInfo::from_bytes(data);
                local
                    .write(&digest, Bytes::from_static(data))
                    .await
                    .unwrap();
                let file = local.local_path(&digest).await.unwrap().unwrap();
                std::fs::File::open(file)
                    .unwrap()
                    .set_modified(SystemTime::now() - idle)
                    .unwrap();
                digest
            }
        };
        let hour = std::time::Duration::from_secs(3600);
        let expired = on_disk(b"dormant, expired from S3", 3 * hour).await;
        let kept = on_disk(b"dormant, still in S3", 3 * hour).await;
        let hot = on_disk(b"in use, never reached S3", std::time::Duration::ZERO).await;
        remote
            .write(&kept, Bytes::from_static(b"dormant, still in S3"))
            .await
            .unwrap();
        let uploaded = store.head(&path(&kept)).await.unwrap().last_modified;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let plain = TieredBackend::new(local.clone(), remote.clone());
        assert!(plain.find_missing(&[expired]).await.unwrap().is_empty());
        assert!(
            !remote.contains(&expired).await.unwrap(),
            "without renewal FindMissingBlobs keeps answering from the disk alone"
        );
        on_disk(b"dormant, expired from S3", 3 * hour).await;

        let cas = TieredBackend::new(local.clone(), remote.clone()).with_remote_renewal(hour);
        assert!(cas
            .find_missing(&[expired, kept, hot])
            .await
            .unwrap()
            .is_empty());
        assert!(
            remote.contains(&expired).await.unwrap(),
            "a dormant blob S3 lost was reported present without uploading it again"
        );
        assert_eq!(
            store.head(&path(&kept)).await.unwrap().last_modified,
            uploaded,
            "a dormant blob S3 still holds was uploaded again instead of left in place"
        );
        assert!(
            !remote.contains(&hot).await.unwrap(),
            "a blob in use was checked against S3 on every FindMissingBlobs"
        );
    }

    #[tokio::test]
    async fn a_blob_only_the_remote_tier_holds_is_renewed_when_reported_present() {
        use object_store::ObjectStore as _;
        let temp = tempfile::TempDir::new().unwrap();
        let local = Arc::new(DiskBackend::new(temp.path()).await.unwrap().without_fsync());
        local.warm_up().await.unwrap();
        let store = Arc::new(InMemory::new());
        let remote: SharedCasBackend = Arc::new(ObjectStoreBackend::new(store.clone(), ""));
        let data = Bytes::from_static(b"evicted from disk, still in S3");
        let digest = DigestInfo::from_bytes(&data);
        let gone = DigestInfo::from_bytes(b"in neither tier");
        remote.write(&digest, data).await.unwrap();
        let path = object_store::path::Path::from(format!("cas/{}", digest.hash_to_string()));
        let uploaded = store.head(&path).await.unwrap().last_modified;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let plain = TieredBackend::new(local.clone(), remote.clone());
        assert!(plain.contains(&digest).await.unwrap());
        assert_eq!(store.head(&path).await.unwrap().last_modified, uploaded);

        let renewing = TieredBackend::new(local.clone(), remote.clone())
            .with_remote_renewal(std::time::Duration::ZERO);
        assert!(renewing.contains(&digest).await.unwrap());
        let renewed = store.head(&path).await.unwrap().last_modified;
        assert!(renewed > uploaded);
        assert_eq!(
            renewing.find_missing(&[digest, gone]).await.unwrap(),
            vec![gone]
        );
        assert!(store.head(&path).await.unwrap().last_modified >= renewed);
        assert!(!local.contains(&digest).await.unwrap());
    }

    #[tokio::test]
    async fn the_blobs_in_use_that_the_remote_tier_lost_are_uploaded_again() {
        let temp = tempfile::TempDir::new().unwrap();
        let (local, remote, cas) = tiers(temp.path()).await;
        let blob = |text: &'static [u8]| (DigestInfo::from_bytes(text), Bytes::from_static(text));
        let (kept, kept_data) = blob(b"listed in the remote tier");
        let (lost, lost_data) = blob(b"in use, expired from the remote tier");
        let (dead, dead_data) = blob(b"unused for weeks, expired from the remote tier");
        for (digest, data) in [(kept, kept_data), (lost, lost_data), (dead, dead_data)] {
            local.write(&digest, data).await.unwrap();
        }
        let weeks_ago = SystemTime::now() - std::time::Duration::from_secs(21 * 24 * 60 * 60);
        let dead_path = local.local_path(&dead).await.unwrap().unwrap();
        std::fs::File::options()
            .write(true)
            .open(dead_path)
            .unwrap()
            .set_modified(weeks_ago)
            .unwrap();

        let outcomes = std::sync::Mutex::new(Vec::new());
        cas.reupload_lost(
            &HashSet::from([kept]),
            SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60),
            2,
            |outcome, size| outcomes.lock().unwrap().push((outcome, size)),
        )
        .await;

        assert_eq!(
            outcomes.into_inner().unwrap(),
            vec![(BackfillOutcome::Uploaded, lost.size as u64)]
        );
        assert!(remote.contains(&lost).await.unwrap());
        assert!(!remote.contains(&dead).await.unwrap());
        assert!(!remote.contains(&kept).await.unwrap());
    }

    #[tokio::test]
    async fn a_write_lands_on_both_tiers() {
        let temp = tempfile::TempDir::new().unwrap();
        let (local, remote, cas) = tiers(temp.path()).await;
        let data = Bytes::from_static(b"durable blob");
        let digest = DigestInfo::from_bytes(&data);
        cas.write(&digest, data.clone()).await.unwrap();
        assert!(local.contains(&digest).await.unwrap());
        assert!(remote.contains(&digest).await.unwrap());

        let streamed = Bytes::from_static(b"streamed durable blob");
        let streamed_digest = DigestInfo::from_bytes(&streamed);
        cas.write_stream(
            &streamed_digest,
            futures::stream::iter([Ok(streamed.clone())]).boxed(),
        )
        .await
        .unwrap();
        assert_eq!(
            remote.read(&streamed_digest).await.unwrap().unwrap(),
            streamed
        );
    }

    #[tokio::test]
    async fn a_blob_only_the_remote_tier_holds_is_served_and_copied_to_disk() {
        let temp = tempfile::TempDir::new().unwrap();
        let (local, remote, cas) = tiers(temp.path()).await;
        let data = Bytes::from_static(b"written before the disk was replaced");
        let digest = DigestInfo::from_bytes(&data);
        remote.write(&digest, data.clone()).await.unwrap();

        assert!(cas.find_missing(&[digest]).await.unwrap().is_empty());
        let streamed: Vec<Bytes> = cas
            .read_stream(&digest, 0, None)
            .await
            .unwrap()
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(streamed.concat(), data);
        assert!(local.contains(&digest).await.unwrap());
        assert!(cas.local_path(&digest).await.unwrap().is_some());

        let absent = DigestInfo::from_bytes(b"nowhere");
        assert_eq!(cas.find_missing(&[absent]).await.unwrap(), vec![absent]);
        assert!(cas.read(&absent).await.unwrap().is_none());
        assert!(cas.local_path(&absent).await.unwrap().is_none());
    }
}
