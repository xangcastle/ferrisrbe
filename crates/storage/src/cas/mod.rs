//! Content Addressable Storage.
//!
//! [`CasBackend`] is the storage contract behind the REAPI CAS and ByteStream
//! services: blobs are addressed by the SHA-256 of their content and are
//! immutable once stored.

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use std::path::PathBuf;
use std::sync::Arc;

use rbe_core::types::DigestInfo;

pub mod backends;
pub mod error;

pub use error::CasError;

/// Result type of CAS operations.
pub type CasResult<T> = Result<T, CasError>;

/// Reads the default [`CasBackend::batch_read`] keeps in flight.
pub const BATCH_READ_CONCURRENCY: usize = 32;

/// Writes the default [`CasBackend::batch_write`] keeps in flight.
pub const BATCH_WRITE_CONCURRENCY: usize = 32;

/// Content-addressed blob store.
///
/// Implementations are shared across request handlers and must support
/// concurrent calls on any mix of digests. The default batch operations
/// run their items concurrently; backends with a native batch API override
/// them to use a single round trip.
#[async_trait]
pub trait CasBackend: Send + Sync + 'static {
    /// Whether a blob with this digest is stored.
    async fn contains(&self, digest: &DigestInfo) -> CasResult<bool>;

    /// The whole blob, or `None` if it is not stored. Large blobs should be
    /// read with [`CasBackend::read_stream`].
    async fn read(&self, digest: &DigestInfo) -> CasResult<Option<Bytes>>;

    /// The blob as a stream of chunks, starting at byte `offset` and yielding
    /// at most `limit` bytes; `None` if it is not stored.
    async fn read_stream(
        &self,
        digest: &DigestInfo,
        offset: usize,
        limit: Option<usize>,
    ) -> CasResult<Option<BoxStream<'static, CasResult<Bytes>>>>;

    /// Stores `data` under `digest`.
    ///
    /// Fails with [`CasError::DigestMismatch`] when `data` does not hash to
    /// `digest`; nothing is stored in that case.
    async fn write(&self, digest: &DigestInfo, data: Bytes) -> CasResult<()>;

    /// Stores the concatenated chunks of `stream` under `digest`.
    ///
    /// The blob becomes visible only once complete and verified against the
    /// digest; a failed or mismatched write leaves nothing behind.
    async fn write_stream(
        &self,
        digest: &DigestInfo,
        stream: BoxStream<'static, CasResult<Bytes>>,
    ) -> CasResult<()>;

    /// The subset of `digests` that is not stored, in input order.
    async fn find_missing(&self, digests: &[DigestInfo]) -> CasResult<Vec<DigestInfo>> {
        let mut missing = Vec::new();
        for digest in digests {
            if !self.contains(digest).await? {
                missing.push(*digest);
            }
        }
        Ok(missing)
    }

    /// [`Self::find_missing`] that also renews every stored blob last written
    /// before `cutoff`, for a store whose retention expires blobs by age: a
    /// blob it reports present then outlives that expiry by at least the time
    /// since `cutoff`. A store without such retention only checks presence.
    async fn find_missing_renewing(
        &self,
        digests: &[DigestInfo],
        _cutoff: chrono::DateTime<chrono::Utc>,
    ) -> CasResult<Vec<DigestInfo>> {
        self.find_missing(digests).await
    }

    /// Each digest paired with its blob, or `None` where it is not stored, in
    /// the order asked; up to [`BATCH_READ_CONCURRENCY`] reads run at once,
    /// so a batch with blobs only in a slow tier does not pay them in series.
    async fn batch_read(
        &self,
        digests: &[DigestInfo],
    ) -> CasResult<Vec<(DigestInfo, Option<Bytes>)>> {
        use futures::{StreamExt, TryStreamExt};
        futures::stream::iter(digests.iter().copied())
            .map(|digest| async move { Ok::<_, CasError>((digest, self.read(&digest).await?)) })
            .buffered(BATCH_READ_CONCURRENCY)
            .try_collect()
            .await
    }

    /// Stores every item and reports the outcome of each one separately, in
    /// the order given; up to [`BATCH_WRITE_CONCURRENCY`] writes run at
    /// once, so a batch of small blobs does not pay a durable write (an
    /// fsync, an upload to the remote tier) per blob in series.
    async fn batch_write(
        &self,
        items: &[(DigestInfo, Bytes)],
    ) -> CasResult<Vec<(DigestInfo, CasResult<()>)>> {
        use futures::StreamExt;
        Ok(futures::stream::iter(items.iter().cloned())
            .map(|(digest, data)| async move { (digest, self.write(&digest, data).await) })
            .buffered(BATCH_WRITE_CONCURRENCY)
            .collect()
            .await)
    }

    /// Removes the blob. Removing a blob that is not stored succeeds.
    async fn delete(&self, digest: &DigestInfo) -> CasResult<()>;

    /// Resets the age of a stored blob, for a store whose retention expires
    /// blobs by age, without moving its bytes. `false` when it cannot: the
    /// blob is not stored, or the store has no such retention.
    async fn renew(&self, _digest: &DigestInfo) -> CasResult<bool> {
        Ok(false)
    }

    /// Number of stored blobs, or `0` for backends that do not track it.
    async fn count_entries(&self) -> u64 {
        0
    }

    /// Total bytes stored, or `0` for backends that do not track it.
    fn size_bytes(&self) -> u64 {
        0
    }

    /// The file holding the blob, for backends that store blobs as local
    /// files; lets callers hardlink instead of copying. `None` when the blob
    /// is not stored or the backend is not local.
    async fn local_path(&self, digest: &DigestInfo) -> CasResult<Option<PathBuf>>;
}

/// Shared handle to a CAS backend.
pub type SharedCasBackend = Arc<dyn CasBackend>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct SlowStore {
        in_flight: AtomicUsize,
        most_in_flight: AtomicUsize,
    }

    #[async_trait]
    impl CasBackend for SlowStore {
        async fn contains(&self, _digest: &DigestInfo) -> CasResult<bool> {
            Ok(false)
        }
        async fn read(&self, _digest: &DigestInfo) -> CasResult<Option<Bytes>> {
            Ok(None)
        }
        async fn read_stream(
            &self,
            _digest: &DigestInfo,
            _offset: usize,
            _limit: Option<usize>,
        ) -> CasResult<Option<BoxStream<'static, CasResult<Bytes>>>> {
            Ok(None)
        }
        async fn write(&self, digest: &DigestInfo, data: Bytes) -> CasResult<()> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if data.is_empty() {
                return Err(CasError::NotFound(digest.hash_to_string()));
            }
            Ok(())
        }
        async fn write_stream(
            &self,
            _digest: &DigestInfo,
            _stream: BoxStream<'static, CasResult<Bytes>>,
        ) -> CasResult<()> {
            Ok(())
        }
        async fn delete(&self, _digest: &DigestInfo) -> CasResult<()> {
            Ok(())
        }
        async fn local_path(&self, _digest: &DigestInfo) -> CasResult<Option<PathBuf>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn a_batch_write_overlaps_its_writes_and_reports_each_in_order() {
        let store = SlowStore::default();
        let items: Vec<(DigestInfo, Bytes)> = (0..BATCH_WRITE_CONCURRENCY + 8)
            .map(|i| {
                let data = Bytes::from(if i == 3 { Vec::new() } else { vec![i as u8; 8] });
                (DigestInfo::from_bytes(&[i as u8]), data)
            })
            .collect();

        let results = store.batch_write(&items).await.unwrap();

        assert_eq!(
            store.most_in_flight.load(Ordering::SeqCst),
            BATCH_WRITE_CONCURRENCY
        );
        let digests: Vec<DigestInfo> = results.iter().map(|(digest, _)| *digest).collect();
        let asked: Vec<DigestInfo> = items.iter().map(|(digest, _)| *digest).collect();
        assert_eq!(digests, asked);
        let failed: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(_, (_, result))| result.is_err())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(failed, vec![3]);
    }
}
