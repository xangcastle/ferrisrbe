//! Coalesces the reads of small blobs into `BatchReadBlobs` calls.
//!
//! An input root of a `node_modules` tree holds thousands of files of a few
//! KiB each, and every one cost a round trip to the CAS of its own. The
//! materializations running on a worker submit their small reads here
//! instead; one task drains whatever is waiting into requests of up to
//! [`BATCH_REQUEST_BYTES`] and [`BATCH_REQUEST_BLOBS`], sends each under one
//! permit of the worker's download semaphore, and hands every caller its
//! blob. Reads of the same digest waiting at once share one entry.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tracing::{debug, warn};

use rbe_core::types::DigestInfo;
use rbe_storage::cas::{CasBackend, CasError, CasResult};

/// Payload of one request, the server's `max_batch_total_size_bytes`.
pub const BATCH_REQUEST_BYTES: i64 = 4 * 1024 * 1024;

/// Digests in one request: the message stays small enough to build and
/// parse quickly even when every blob is empty.
pub const BATCH_REQUEST_BLOBS: usize = 1000;

type Reply = oneshot::Sender<CasResult<Option<Bytes>>>;

struct Read {
    digest: DigestInfo,
    reply: Reply,
}

/// Handle to the coalescing task; dropping every handle stops it.
pub struct BlobBatcher {
    reads: mpsc::UnboundedSender<Read>,
    max_blob_bytes: i64,
}

impl BlobBatcher {
    /// Starts the task on the current Tokio runtime. Blobs larger than
    /// `max_blob_bytes` (at most [`BATCH_REQUEST_BYTES`]) are not batched.
    pub fn spawn(cas: Arc<dyn CasBackend>, permits: Arc<Semaphore>, max_blob_bytes: i64) -> Self {
        let (reads, queue) = mpsc::unbounded_channel();
        tokio::spawn(coalesce(queue, cas, permits));
        Self {
            reads,
            max_blob_bytes: max_blob_bytes.min(BATCH_REQUEST_BYTES),
        }
    }

    /// Whether a blob of this digest goes through [`BlobBatcher::read`].
    pub fn batches(&self, digest: &DigestInfo) -> bool {
        digest.size <= self.max_blob_bytes
    }

    /// The blob, or `None` when the CAS does not hold it. A failed request
    /// fails every read it carried.
    pub async fn read(&self, digest: DigestInfo) -> CasResult<Option<Bytes>> {
        let (reply, answer) = oneshot::channel();
        self.reads
            .send(Read { digest, reply })
            .map_err(|_| CasError::Storage("the blob batcher has stopped".into()))?;
        answer
            .await
            .map_err(|_| CasError::Storage("the blob batcher dropped a read".into()))?
    }
}

/// Reads of one request, by digest, in the order they arrived.
#[derive(Default)]
struct Batch {
    digests: Vec<DigestInfo>,
    replies: HashMap<DigestInfo, Vec<Reply>>,
    bytes: i64,
}

impl Batch {
    /// Adds `read` unless it would take the request past its limits; a read
    /// of a digest already in the batch always fits.
    fn try_add(&mut self, read: Read) -> Result<(), Read> {
        if let Some(waiting) = self.replies.get_mut(&read.digest) {
            waiting.push(read.reply);
            return Ok(());
        }
        let size = read.digest.size.max(0);
        let full = self.digests.len() >= BATCH_REQUEST_BLOBS
            || (!self.digests.is_empty() && self.bytes + size > BATCH_REQUEST_BYTES);
        if full {
            return Err(read);
        }
        self.bytes += size;
        self.digests.push(read.digest);
        self.replies.insert(read.digest, vec![read.reply]);
        Ok(())
    }

    async fn fetch(self, cas: &dyn CasBackend) {
        debug!(
            "BatchReadBlobs of {} blobs, {} bytes",
            self.digests.len(),
            self.bytes
        );
        let Self {
            digests,
            mut replies,
            ..
        } = self;
        match cas.batch_read(&digests).await {
            Ok(found) => {
                for (digest, data) in found {
                    for reply in replies.remove(&digest).into_iter().flatten() {
                        let _ = reply.send(Ok(data.clone()));
                    }
                }
                for reply in replies.into_values().flatten() {
                    let _ = reply.send(Ok(None));
                }
            }
            Err(e) => {
                warn!("BatchReadBlobs of {} blobs failed: {e}", digests.len());
                let message = e.to_string();
                for reply in replies.into_values().flatten() {
                    let _ = reply.send(Err(CasError::Storage(message.clone())));
                }
            }
        }
    }
}

/// Waits for a read, takes every other read already queued into requests,
/// and sends each request as soon as a permit frees up, so the reads that
/// arrive meanwhile gather into the next one.
async fn coalesce(
    mut queue: mpsc::UnboundedReceiver<Read>,
    cas: Arc<dyn CasBackend>,
    permits: Arc<Semaphore>,
) {
    let mut carried: Option<Read> = None;
    loop {
        let first = match carried.take() {
            Some(read) => read,
            None => match queue.recv().await {
                Some(read) => read,
                None => return,
            },
        };
        let Ok(permit) = permits.clone().acquire_owned().await else {
            return;
        };
        let mut batch = Batch::default();
        if let Err(read) = batch.try_add(first) {
            carried = Some(read);
        }
        tokio::task::yield_now().await;
        while carried.is_none() {
            match queue.try_recv() {
                Ok(read) => {
                    if let Err(read) = batch.try_add(read) {
                        carried = Some(read);
                    }
                }
                Err(_) => break,
            }
        }
        let cas = cas.clone();
        tokio::spawn(async move {
            batch.fetch(cas.as_ref()).await;
            drop(permit);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A CAS that counts the `BatchReadBlobs` it receives and the digests in
    /// each.
    struct CountingCas {
        inner: Arc<rbe_storage::cas::backends::DiskBackend>,
        batches: AtomicUsize,
        largest: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CasBackend for CountingCas {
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
        ) -> CasResult<Option<futures::stream::BoxStream<'static, CasResult<Bytes>>>> {
            self.inner.read_stream(digest, offset, limit).await
        }
        async fn batch_read(
            &self,
            digests: &[DigestInfo],
        ) -> CasResult<Vec<(DigestInfo, Option<Bytes>)>> {
            self.batches.fetch_add(1, Ordering::SeqCst);
            self.largest.fetch_max(digests.len(), Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            self.inner.batch_read(digests).await
        }
        async fn write(&self, digest: &DigestInfo, data: Bytes) -> CasResult<()> {
            self.inner.write(digest, data).await
        }
        async fn write_stream(
            &self,
            digest: &DigestInfo,
            stream: futures::stream::BoxStream<'static, CasResult<Bytes>>,
        ) -> CasResult<()> {
            self.inner.write_stream(digest, stream).await
        }
        async fn delete(&self, digest: &DigestInfo) -> CasResult<()> {
            self.inner.delete(digest).await
        }
        async fn local_path(&self, _digest: &DigestInfo) -> CasResult<Option<std::path::PathBuf>> {
            Ok(None)
        }
    }

    async fn counting_cas() -> (tempfile::TempDir, Arc<CountingCas>) {
        let temp = tempfile::TempDir::new().unwrap();
        let inner = Arc::new(
            rbe_storage::cas::backends::DiskBackend::new(temp.path())
                .await
                .unwrap(),
        );
        let cas = Arc::new(CountingCas {
            inner,
            batches: AtomicUsize::new(0),
            largest: AtomicUsize::new(0),
        });
        (temp, cas)
    }

    #[tokio::test]
    async fn concurrent_reads_share_requests_and_each_gets_its_blob() {
        let (_temp, cas) = counting_cas().await;
        let mut stored = Vec::new();
        for i in 0..300 {
            let content = Bytes::from(format!("blob {i}"));
            let digest = DigestInfo::from_bytes(&content);
            cas.write(&digest, content.clone()).await.unwrap();
            stored.push((digest, content));
        }
        let batcher = Arc::new(BlobBatcher::spawn(
            cas.clone(),
            Arc::new(Semaphore::new(2)),
            1024,
        ));

        let reads = stored.iter().map(|(digest, _)| {
            let batcher = batcher.clone();
            let digest = *digest;
            tokio::spawn(async move { batcher.read(digest).await })
        });
        let results = futures::future::join_all(reads).await;

        for ((_, content), result) in stored.iter().zip(results) {
            assert_eq!(result.unwrap().unwrap().as_ref(), Some(content));
        }
        let batches = cas.batches.load(Ordering::SeqCst);
        assert!(batches < 30, "300 reads took {batches} requests");
    }

    #[tokio::test]
    async fn a_missing_blob_is_none_and_a_repeated_digest_is_answered_twice() {
        let (_temp, cas) = counting_cas().await;
        let content = Bytes::from_static(b"present");
        let present = DigestInfo::from_bytes(&content);
        cas.write(&present, content.clone()).await.unwrap();
        let missing = DigestInfo::from_bytes(b"never stored");
        let batcher = BlobBatcher::spawn(cas.clone(), Arc::new(Semaphore::new(1)), 1024);

        let (a, b, c) = tokio::join!(
            batcher.read(present),
            batcher.read(present),
            batcher.read(missing)
        );

        assert_eq!(a.unwrap(), Some(content.clone()));
        assert_eq!(b.unwrap(), Some(content));
        assert_eq!(c.unwrap(), None);
    }

    #[test]
    fn a_request_stays_within_the_server_limit() {
        let mut batch = Batch::default();
        let big = |n: u8| {
            let (reply, _) = oneshot::channel();
            Read {
                digest: DigestInfo {
                    hash: [n; 32],
                    size: BATCH_REQUEST_BYTES / 2,
                },
                reply,
            }
        };
        assert!(batch.try_add(big(1)).is_ok());
        assert!(batch.try_add(big(2)).is_ok());
        assert!(batch.try_add(big(3)).is_err());
        assert_eq!(batch.bytes, BATCH_REQUEST_BYTES);
    }
}
