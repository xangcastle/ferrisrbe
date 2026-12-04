//! The disk Action Cache in front of the shared one on an object store.
//!
//! Writes reach both tiers before they are acknowledged, so a result any
//! server stored is visible to every other one. Reads are served from disk;
//! a result only the remote tier holds is copied to disk when read. An entry
//! the disk had before the remote tier existed is uploaded in the
//! background when read from disk, so the hot part of the cache moves to the
//! remote tier without a migration; [`TieredActionCache::backfill`] moves the
//! rest. With [`TieredActionCache::with_renewal`], a hit also renews its
//! remote entry when it is getting old, so a bucket lifecycle that expires
//! objects by age keeps the results builds still use.
//!
//! An image's manifest ([`is_image_record`]) is the exception: its name, such
//! as `warm/<profile>/latest`, is overwritten on every publish, and the disk
//! of another server keeps the one it read before. It is always read from
//! the remote tier: its copy on disk only answers while that tier fails, is
//! dropped once the remote tier no longer has it, and is never uploaded
//! back.
//!
//! Any other entry another server overwrites, say a result rebuilt with
//! `--noremote_accept_cached`, reaches this server's disk through
//! revalidation: a hit compares its entry with the remote tier in the
//! background at most once per [`REVALIDATE_EVERY`], and takes the remote
//! one when they differ. A server that was down while the entry changed
//! catches up the same way, so a stale entry lasts at most one window and
//! one read.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use futures::stream::{self, StreamExt};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::cache::action_cache::{
    ActionCacheGetResult, ActionCacheHitTier, ActionCacheStore, CacheActionResult,
};
use crate::cache::disk_action_cache::DiskActionCache;
use crate::cache::object_action_cache::ObjectActionCache;
use crate::cas::backends::{BackfillOutcome, Renewal};
use rbe_core::types::DigestInfo;
use rbe_core::warm_protocol::IMAGE_MANIFEST_PATH;
use rbe_proto::build::bazel::remote::execution::v2::ActionResult as ProtoActionResult;

/// Uploads of disk entries to the remote tier in flight at once. A disk hit
/// that finds none free skips its upload; the next one retries it.
const PROMOTIONS_IN_FLIGHT: usize = 64;

/// Entries remembered as recently renewed; past it a hit checks again.
const RENEWED_CAPACITY: u64 = 1 << 20;

/// How long a hit trusts an entry before comparing it with the remote tier.
pub const REVALIDATE_EVERY: Duration = Duration::from_secs(60 * 60);

/// Entries remembered as recently revalidated, a few tens of MB at most;
/// past it a hit compares again.
const REVALIDATED_CAPACITY: u64 = 1 << 18;

/// Comparisons with the remote tier in flight at once. A hit that finds
/// none free skips its comparison; the next hit retries it.
const REVALIDATIONS_IN_FLIGHT: usize = 64;

/// Whether `result` records an image's manifest, as `ferris-runner image push`
/// writes it: its only output is [`IMAGE_MANIFEST_PATH`], a path no Bazel
/// action outputs at the root of its execroot.
pub fn is_image_record(result: &ProtoActionResult) -> bool {
    matches!(&result.output_files[..], [file] if file.path == IMAGE_MANIFEST_PATH)
        && result.output_directories.is_empty()
        && result.output_symlinks.is_empty()
        && result.exit_code == 0
}

/// The lock a revalidation's replacement holds while it writes.
type Writing = Arc<tokio::sync::Mutex<()>>;

/// The revalidations running, one per digest, each with a token of its own
/// and a lock its replacement holds while it writes.
#[derive(Default)]
struct InFlight {
    next: std::sync::atomic::AtomicU64,
    running: std::sync::Mutex<HashMap<DigestInfo, (u64, Writing)>>,
}

/// A revalidation's hold on its digest; dropping it frees the digest.
struct Claim {
    in_flight: Arc<InFlight>,
    digest: DigestInfo,
    token: u64,
    writing: Writing,
}

impl InFlight {
    /// Claims `digest` for a revalidation, with the permit `permit` gives,
    /// unless one already runs for it or there is no permit.
    fn claim<P>(
        self: &Arc<Self>,
        digest: DigestInfo,
        permit: impl FnOnce() -> Option<P>,
    ) -> Option<(P, Claim)> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if running.contains_key(&digest) {
            return None;
        }
        let permit = permit()?;
        let token = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let writing = Arc::new(tokio::sync::Mutex::new(()));
        running.insert(digest, (token, writing.clone()));
        Some((
            permit,
            Claim {
                in_flight: self.clone(),
                digest,
                token,
                writing,
            },
        ))
    }

    /// Takes `digest` away from the revalidation running for it, if any,
    /// and returns the lock its replacement holds while it writes: a local
    /// write that waits on it lands after that replacement, and any later
    /// one sees its claim gone.
    fn overtake(&self, digest: &DigestInfo) -> Option<Writing> {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(digest)
            .map(|(_, writing)| writing)
    }
}

impl Claim {
    /// Whether no local write or removal has overtaken this claim.
    fn current(&self) -> bool {
        self.in_flight
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.digest)
            .is_some_and(|(token, _)| *token == self.token)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut running = self
            .in_flight
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if running
            .get(&self.digest)
            .is_some_and(|(token, _)| *token == self.token)
        {
            running.remove(&self.digest);
        }
    }
}

fn revalidated_within(every: Duration) -> moka::future::Cache<DigestInfo, ()> {
    moka::future::Cache::builder()
        .max_capacity(REVALIDATED_CAPACITY)
        .time_to_live(every)
        .build()
}

/// [`DiskActionCache`] backed by a shared [`ObjectActionCache`].
pub struct TieredActionCache {
    local: Arc<DiskActionCache>,
    remote: Arc<ObjectActionCache>,
    promotions: Arc<Semaphore>,
    /// Age past which a hit renews the remote entry; `None` only uploads
    /// an entry the remote tier lacks.
    renew_after: Option<Duration>,
    /// Entries a hit found or made fresh within `renew_after`, so a hot
    /// entry costs one request per window.
    renewed: moka::future::Cache<DigestInfo, ()>,
    revalidations: Arc<Semaphore>,
    /// The comparison running for each digest, so a hot entry runs one at a
    /// time and a local write can stop one from replacing what it wrote.
    in_flight: Arc<InFlight>,
    /// Entries compared with the remote tier within the revalidation window.
    revalidated: moka::future::Cache<DigestInfo, ()>,
}

impl TieredActionCache {
    pub fn new(local: Arc<DiskActionCache>, remote: Arc<ObjectActionCache>) -> Self {
        Self {
            local,
            remote,
            promotions: Arc::new(Semaphore::new(PROMOTIONS_IN_FLIGHT)),
            renew_after: None,
            renewed: moka::future::Cache::new(0),
            revalidations: Arc::new(Semaphore::new(REVALIDATIONS_IN_FLIGHT)),
            in_flight: Arc::new(InFlight::default()),
            revalidated: revalidated_within(REVALIDATE_EVERY),
        }
    }

    /// Makes a hit trust its entry for `every` before comparing it with the
    /// remote tier again, instead of [`REVALIDATE_EVERY`].
    pub fn with_revalidation(mut self, every: Duration) -> Self {
        self.revalidated = revalidated_within(every);
        self
    }

    /// Compares the entry a hit served with the remote tier, off the
    /// request path, and replaces it when the remote tier holds another
    /// one. One the remote tier lacks is left to [`Self::promote`]. A digest
    /// runs one comparison at a time, and one that a local write or removal
    /// overtook, or whose disk entry cannot be read, replaces nothing.
    fn revalidate(&self, result: &CacheActionResult) {
        if self.revalidated.contains_key(&result.digest) {
            return;
        }
        let Some((permit, claim)) = self.in_flight.claim(result.digest, || {
            self.revalidations.clone().try_acquire_owned().ok()
        }) else {
            return;
        };
        let local = self.local.clone();
        let remote = self.remote.clone();
        let revalidated = self.revalidated.clone();
        let served = result.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let digest = served.digest;
            match remote.get(&digest).await {
                Ok(Some(proto)) if proto != served.proto => {
                    let _writing = claim.writing.lock().await;
                    if !claim.current() {
                        return;
                    }
                    match local.read_untracked(&digest).await {
                        Ok(current) if current.as_ref().is_none_or(|current| *current == served.proto) => {
                            info!(
                                "Action result {:?} changed in the remote tier; replacing the copy on disk",
                                digest
                            );
                            local
                                .put(digest, CacheActionResult::new(digest, proto))
                                .await;
                            revalidated.insert(digest, ()).await;
                        }
                        Ok(_) => revalidated.insert(digest, ()).await,
                        Err(e) => warn!(
                            "Not revalidating action result {:?}: its disk entry cannot be read: {}",
                            digest, e
                        ),
                    }
                }
                Ok(_) => revalidated.insert(digest, ()).await,
                Err(e) => warn!(
                    "Failed to revalidate action result {:?} against the remote tier: {}",
                    digest, e
                ),
            }
        });
    }

    /// Makes every hit, from memory or disk, renew the remote entry when it
    /// was last written more than `after` ago.
    pub fn with_renewal(mut self, after: Duration) -> Self {
        self.renew_after = Some(after);
        self.renewed = moka::future::Cache::builder()
            .max_capacity(RENEWED_CAPACITY)
            .time_to_live(after)
            .build();
        self
    }

    /// Uploads a disk entry the remote tier lacks, or renews one getting
    /// old, off the request path.
    fn promote(&self, result: &CacheActionResult) {
        if self.renew_after.is_some() && self.renewed.contains_key(&result.digest) {
            return;
        }
        let Ok(permit) = self.promotions.clone().try_acquire_owned() else {
            return;
        };
        let remote = self.remote.clone();
        let renewed = self.renewed.clone();
        let renew_after = self.renew_after;
        let result = result.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let present = match renew_after {
                Some(after) => {
                    let cutoff = chrono::Utc::now()
                        - chrono::Duration::from_std(after).unwrap_or(chrono::Duration::MAX);
                    remote
                        .renew_if_older(&result.digest, cutoff)
                        .await
                        .map(|renewal| renewal != Renewal::Missing)
                }
                None => remote.contains(&result.digest).await,
            };
            let uploaded = match present {
                Ok(true) => Ok(()),
                Ok(false) if is_image_record(&result.proto) => Ok(()),
                Ok(false) => remote.put(&result.digest, &result.proto).await,
                Err(e) => Err(e),
            };
            match uploaded {
                Ok(()) if renew_after.is_some() => renewed.insert(result.digest, ()).await,
                Ok(()) => {}
                Err(e) => warn!("Failed to promote action result {:?}: {}", result.digest, e),
            }
        });
    }
}

impl TieredActionCache {
    /// Uploads every disk entry whose action hash `stored`, a listing of the
    /// remote tier, lacks, `concurrency` at a time, and reports each one with
    /// its encoded size to `on_entry`. Disk reads do not count as uses; an
    /// entry expired or evicted meanwhile is reported as
    /// [`BackfillOutcome::Evicted`].
    pub async fn backfill(
        &self,
        stored: &HashSet<[u8; 32]>,
        concurrency: usize,
        on_entry: impl Fn(BackfillOutcome, u64),
    ) {
        let missing: Vec<DigestInfo> = self
            .local
            .digests()
            .into_iter()
            .filter(|digest| !stored.contains(&digest.hash))
            .collect();
        stream::iter(missing)
            .map(|digest| async move { self.upload(&digest).await })
            .buffer_unordered(concurrency.max(1))
            .for_each(|(outcome, size)| {
                on_entry(outcome, size);
                async {}
            })
            .await;
    }

    async fn upload(&self, digest: &DigestInfo) -> (BackfillOutcome, u64) {
        let result = match self.local.read_untracked(digest).await {
            Ok(Some(result)) => result,
            Ok(None) => return (BackfillOutcome::Evicted, 0),
            Err(e) => {
                warn!(
                    "Backfill of action result {:?} could not read it from disk: {}",
                    digest, e
                );
                return (BackfillOutcome::Failed, 0);
            }
        };
        let size = prost::Message::encoded_len(&result) as u64;
        match self.remote.put(digest, &result).await {
            Ok(()) => (BackfillOutcome::Uploaded, size),
            Err(e) => {
                warn!("Backfill of action result {:?} failed: {}", digest, e);
                (BackfillOutcome::Failed, size)
            }
        }
    }
}

#[async_trait::async_trait]
impl ActionCacheStore for TieredActionCache {
    async fn get(&self, digest: &DigestInfo) -> Option<CacheActionResult> {
        self.get_with_tier(digest).await.result
    }

    async fn get_with_tier(&self, digest: &DigestInfo) -> ActionCacheGetResult {
        let local = self.local.get_with_tier(digest).await;
        let image = local
            .result
            .as_ref()
            .is_some_and(|result| is_image_record(&result.proto));
        match local.tier {
            ActionCacheHitTier::L1 | ActionCacheHitTier::L2 if image => {}
            ActionCacheHitTier::L1 => {
                if let Some(result) = &local.result {
                    if self.renew_after.is_some() {
                        self.promote(result);
                    }
                    self.revalidate(result);
                }
                return local;
            }
            ActionCacheHitTier::L2 => {
                if let Some(result) = &local.result {
                    self.promote(result);
                    self.revalidate(result);
                }
                return local;
            }
            ActionCacheHitTier::Miss | ActionCacheHitTier::Remote => {}
        }
        match self.remote.get(digest).await {
            Ok(Some(proto)) => {
                let result = CacheActionResult::new(*digest, proto);
                if local.result.as_ref().map(|local| &local.proto) != Some(&result.proto) {
                    self.local.put(*digest, result.clone()).await;
                }
                self.revalidated.insert(*digest, ()).await;
                ActionCacheGetResult {
                    result: Some(result),
                    tier: ActionCacheHitTier::Remote,
                }
            }
            Ok(None) if image => {
                self.local.remove(digest).await;
                ActionCacheGetResult {
                    result: None,
                    tier: ActionCacheHitTier::Miss,
                }
            }
            Ok(None) => local,
            Err(e) => {
                warn!(
                    "Failed to read action result {:?} from the remote tier: {}",
                    digest, e
                );
                local
            }
        }
    }

    /// A remote failure is logged, not returned: a cache write must not fail
    /// the build that produced it.
    async fn put(&self, digest: DigestInfo, result: CacheActionResult) {
        let remote = self.remote.put(&digest, &result.proto);
        let local = async {
            let overtaken = self.in_flight.overtake(&digest);
            let _writing = match &overtaken {
                Some(writing) => Some(writing.lock().await),
                None => None,
            };
            self.local.put(digest, result.clone()).await;
        };
        let ((), stored) = tokio::join!(local, remote);
        match stored {
            Ok(()) => self.revalidated.insert(digest, ()).await,
            Err(e) => warn!(
                "Failed to store action result {:?} in the remote tier: {}",
                digest, e
            ),
        }
    }

    async fn remove(&self, digest: &DigestInfo) {
        let overtaken = self.in_flight.overtake(digest);
        let _writing = match &overtaken {
            Some(writing) => Some(writing.lock().await),
            None => None,
        };
        self.revalidated.invalidate(digest).await;
        self.local.remove(digest).await;
        if let Err(e) = self.remote.remove(digest).await {
            warn!(
                "Failed to remove action result {:?} from the remote tier: {}",
                digest, e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;
    use rbe_proto::build::bazel::remote::execution::v2::ActionResult as ProtoActionResult;
    use std::path::Path;
    use std::time::Duration;
    use tempfile::TempDir;

    const MINUTE: Duration = Duration::from_secs(60);

    fn result(digest: DigestInfo, exit_code: i32) -> CacheActionResult {
        CacheActionResult::new(
            digest,
            ProtoActionResult {
                exit_code,
                ..Default::default()
            },
        )
    }

    async fn disk(root: &Path) -> Arc<DiskActionCache> {
        Arc::new(
            DiskActionCache::new(root, 1, MINUTE, 100, MINUTE)
                .await
                .unwrap(),
        )
    }

    fn shared() -> Arc<ObjectActionCache> {
        Arc::new(ObjectActionCache::new(
            Arc::new(InMemory::new()),
            String::new(),
        ))
    }

    fn action(byte: u8) -> DigestInfo {
        DigestInfo::new(&format!("{byte:02x}").repeat(32), 140).unwrap()
    }

    #[tokio::test]
    async fn a_hit_renews_an_old_remote_entry_once_per_window_and_restores_a_lost_one() {
        use object_store::ObjectStore;
        let store = Arc::new(InMemory::new());
        let remote = Arc::new(ObjectActionCache::new(store.clone(), String::new()));
        let dir = TempDir::new().unwrap();
        let window = Duration::from_millis(200);
        let cache =
            TieredActionCache::new(disk(dir.path()).await, remote.clone()).with_renewal(window);
        let key = object_store::path::Path::from(format!("ac/{}", action(1).hash_to_string()));
        let age = || async { store.head(&key).await.map(|meta| meta.last_modified) };
        let settled = |since: chrono::DateTime<chrono::Utc>| async move {
            for _ in 0..100 {
                if age().await.is_ok_and(|at| at >= since) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        };
        cache.put(action(1), result(action(1), 7)).await;
        let written = age().await.unwrap();

        cache.get(&action(1)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            age().await.unwrap(),
            written,
            "a fresh entry is left as it is"
        );

        tokio::time::sleep(window + Duration::from_millis(50)).await;
        let old = chrono::Utc::now();
        cache.get(&action(1)).await.unwrap();
        assert!(
            settled(old).await,
            "a hit renews an entry older than the window"
        );
        let renewed = age().await.unwrap();
        cache.get(&action(1)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(age().await.unwrap(), renewed, "once per window");

        tokio::time::sleep(window + Duration::from_millis(50)).await;
        remote.remove(&action(1)).await.unwrap();
        let lost = chrono::Utc::now();
        cache.get(&action(1)).await.unwrap();
        assert!(
            settled(lost).await,
            "a hit uploads an entry the remote tier lost"
        );
        assert_eq!(remote.get(&action(1)).await.unwrap().unwrap().exit_code, 7);
    }

    #[tokio::test]
    async fn backfill_uploads_the_entries_only_the_disk_holds() {
        let remote = shared();
        let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let local = disk(a.path()).await;
        let cache = TieredActionCache::new(local.clone(), remote.clone());
        local.put(action(1), result(action(1), 1)).await;
        local.put(action(2), result(action(2), 2)).await;
        cache.put(action(3), result(action(3), 3)).await;

        let stored = remote.stored_hashes().await.unwrap();
        assert_eq!(stored, HashSet::from([action(3).hash]));
        let outcomes = std::sync::Mutex::new(Vec::new());
        cache
            .backfill(&stored, 4, |outcome, _| {
                outcomes.lock().unwrap().push(outcome)
            })
            .await;
        assert_eq!(
            outcomes.into_inner().unwrap(),
            vec![BackfillOutcome::Uploaded, BackfillOutcome::Uploaded]
        );

        let other = TieredActionCache::new(disk(b.path()).await, remote);
        for (byte, exit_code) in [(1, 1), (2, 2), (3, 3)] {
            let read = other.get(&action(byte)).await.unwrap();
            assert_eq!(read.proto.exit_code, exit_code);
        }
    }

    #[tokio::test]
    async fn an_expired_entry_is_not_backfilled() {
        let dir = TempDir::new().unwrap();
        let local = Arc::new(
            DiskActionCache::new(dir.path(), 1, Duration::from_millis(1), 100, MINUTE)
                .await
                .unwrap(),
        );
        let cache = TieredActionCache::new(local.clone(), shared());
        local.put(action(1), result(action(1), 0)).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let outcomes = std::sync::Mutex::new(Vec::new());
        cache
            .backfill(&HashSet::new(), 1, |outcome, _| {
                outcomes.lock().unwrap().push(outcome)
            })
            .await;
        assert_eq!(
            outcomes.into_inner().unwrap(),
            vec![BackfillOutcome::Evicted]
        );
    }

    #[tokio::test]
    async fn a_result_stored_by_one_server_is_read_by_another_from_an_empty_disk() {
        let remote = shared();
        let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let first = TieredActionCache::new(disk(a.path()).await, remote.clone());
        let second_disk = disk(b.path()).await;
        let second = TieredActionCache::new(second_disk.clone(), remote.clone());
        let digest = DigestInfo::from_bytes(b"action");

        first.put(digest, result(digest, 5)).await;
        assert!(remote.contains(&digest).await.unwrap());

        let read = second.get_with_tier(&digest).await;
        assert_eq!(read.tier, ActionCacheHitTier::Remote);
        assert_eq!(read.result.unwrap().proto.exit_code, 5);
        assert_eq!(
            second_disk.get_with_tier(&digest).await.tier,
            ActionCacheHitTier::L1,
            "a remote hit is copied to the disk tier"
        );
    }

    #[tokio::test]
    async fn a_disk_entry_written_before_the_remote_tier_is_promoted_when_read() {
        let dir = TempDir::new().unwrap();
        let digest = DigestInfo::from_bytes(b"legacy");
        disk(dir.path()).await.put(digest, result(digest, 1)).await;

        let remote = shared();
        let tiered = TieredActionCache::new(disk(dir.path()).await, remote.clone());
        assert_eq!(
            tiered.get_with_tier(&digest).await.tier,
            ActionCacheHitTier::L2
        );
        for _ in 0..100 {
            if remote.contains(&digest).await.unwrap() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the disk entry never reached the remote tier");
    }

    #[tokio::test]
    async fn a_removed_result_is_gone_from_both_tiers() {
        let dir = TempDir::new().unwrap();
        let remote = shared();
        let tiered = TieredActionCache::new(disk(dir.path()).await, remote.clone());
        let digest = DigestInfo::from_bytes(b"stale");

        tiered.put(digest, result(digest, 0)).await;
        tiered.remove(&digest).await;

        assert!(!remote.contains(&digest).await.unwrap());
        assert_eq!(
            tiered.get_with_tier(&digest).await.tier,
            ActionCacheHitTier::Miss
        );
    }

    fn image(digest: DigestInfo, manifest: &[u8]) -> CacheActionResult {
        use rbe_proto::build::bazel::remote::execution::v2::{Digest, OutputFile};
        let stored = DigestInfo::from_bytes(manifest);
        CacheActionResult::new(
            digest,
            ProtoActionResult {
                output_files: vec![OutputFile {
                    path: IMAGE_MANIFEST_PATH.to_string(),
                    digest: Some(Digest {
                        hash: stored.hash_to_string(),
                        size_bytes: stored.size,
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
    }

    fn manifest_of(result: &CacheActionResult) -> String {
        result.proto.output_files[0]
            .digest
            .as_ref()
            .unwrap()
            .hash
            .clone()
    }

    #[test]
    fn only_a_lone_manifest_at_the_root_is_an_image_record() {
        let key = action(1);
        assert!(is_image_record(&image(key, b"m").proto));
        assert!(!is_image_record(&result(key, 0).proto));

        let mut nested = image(key, b"m").proto;
        nested.output_files[0].path = "bazel-out/k8-fastbuild/bin/manifest.json".to_string();
        assert!(!is_image_record(&nested));
        let mut failed = image(key, b"m").proto;
        failed.exit_code = 1;
        assert!(!is_image_record(&failed));
        let mut more = image(key, b"m").proto;
        more.output_files.push(more.output_files[0].clone());
        assert!(!is_image_record(&more));
    }

    #[tokio::test]
    async fn an_image_name_another_server_overwrote_is_read_anew() {
        let remote = shared();
        let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let publisher =
            TieredActionCache::new(disk(a.path()).await, remote.clone()).with_renewal(MINUTE);
        let reader =
            TieredActionCache::new(disk(b.path()).await, remote.clone()).with_renewal(MINUTE);
        let latest = DigestInfo::from_bytes(b"warm/p/latest");

        publisher.put(latest, image(latest, b"generation 1")).await;
        let first = reader.get(&latest).await.unwrap();
        publisher.put(latest, image(latest, b"generation 2")).await;

        let read = reader.get_with_tier(&latest).await;
        assert_eq!(read.tier, ActionCacheHitTier::Remote);
        assert_ne!(
            manifest_of(read.result.as_ref().unwrap()),
            manifest_of(&first)
        );
        assert_eq!(
            manifest_of(read.result.as_ref().unwrap()),
            manifest_of(&image(latest, b"generation 2"))
        );
    }

    #[tokio::test]
    async fn an_image_the_remote_tier_lost_is_a_miss_and_never_uploaded_back() {
        let remote = shared();
        let dir = TempDir::new().unwrap();
        let local = disk(dir.path()).await;
        let cache = TieredActionCache::new(local.clone(), remote.clone()).with_renewal(MINUTE);
        let latest = DigestInfo::from_bytes(b"warm/p/latest");
        cache.put(latest, image(latest, b"generation 1")).await;
        cache.get(&latest).await.unwrap();

        remote.remove(&latest).await.unwrap();
        let read = cache.get_with_tier(&latest).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(read.tier, ActionCacheHitTier::Miss);
        assert!(read.result.is_none());
        assert!(!remote.contains(&latest).await.unwrap());
        assert!(
            local.get(&latest).await.is_none(),
            "the stale copy is dropped"
        );
    }

    #[tokio::test]
    async fn an_image_on_disk_is_never_promoted_to_a_remote_tier_that_lacks_it() {
        let dir = TempDir::new().unwrap();
        let latest = DigestInfo::from_bytes(b"warm/p/latest");
        disk(dir.path())
            .await
            .put(latest, image(latest, b"old"))
            .await;
        let remote = shared();
        let cache = TieredActionCache::new(disk(dir.path()).await, remote.clone());

        cache.promote(&image(latest, b"old"));
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(!remote.contains(&latest).await.unwrap());
    }

    async fn eventually_reads(
        cache: &TieredActionCache,
        digest: &DigestInfo,
        exit_code: i32,
    ) -> bool {
        for _ in 0..200 {
            if cache.get(digest).await.unwrap().proto.exit_code == exit_code {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_result_another_server_overwrote_reaches_this_disk_on_a_later_hit() {
        let remote = shared();
        let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let window = Duration::from_millis(200);
        let writer = TieredActionCache::new(disk(a.path()).await, remote.clone());
        let reader =
            TieredActionCache::new(disk(b.path()).await, remote.clone()).with_revalidation(window);
        let key = action(1);

        writer.put(key, result(key, 1)).await;
        assert_eq!(reader.get(&key).await.unwrap().proto.exit_code, 1);
        writer.put(key, result(key, 2)).await;
        tokio::time::sleep(window).await;

        assert!(
            eventually_reads(&reader, &key, 2).await,
            "the overwritten result replaces the copy on the reader's disk"
        );
    }

    #[tokio::test]
    async fn a_hit_compares_with_the_remote_tier_once_per_window() {
        let remote = shared();
        let dir = TempDir::new().unwrap();
        let window = Duration::from_millis(300);
        let cache = TieredActionCache::new(disk(dir.path()).await, remote.clone())
            .with_revalidation(window);
        let key = action(1);
        cache.put(key, result(key, 1)).await;

        remote.put(&key, &result(key, 2).proto).await.unwrap();
        cache.get(&key).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            cache.get(&key).await.unwrap().proto.exit_code,
            1,
            "within the window the entry is trusted"
        );

        tokio::time::sleep(window).await;
        assert!(
            eventually_reads(&cache, &key, 2).await,
            "past it, it is compared again"
        );
    }

    #[tokio::test]
    async fn a_server_that_was_down_while_an_entry_changed_catches_up() {
        let remote = shared();
        let dir = TempDir::new().unwrap();
        let key = action(1);
        TieredActionCache::new(disk(dir.path()).await, remote.clone())
            .put(key, result(key, 1))
            .await;
        remote.put(&key, &result(key, 2).proto).await.unwrap();

        let restarted = TieredActionCache::new(disk(dir.path()).await, remote.clone());
        assert_eq!(
            restarted.get_with_tier(&key).await.tier,
            ActionCacheHitTier::L2
        );
        assert!(eventually_reads(&restarted, &key, 2).await);
    }

    /// An object store that counts reads and, while `hold` is set, keeps
    /// each read's response, already fetched, until the test releases it.
    #[derive(Debug, Default)]
    struct GatedStore {
        inner: InMemory,
        gets: std::sync::atomic::AtomicUsize,
        hold: std::sync::atomic::AtomicBool,
        reached: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl std::fmt::Display for GatedStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "GatedStore")
        }
    }

    #[async_trait::async_trait]
    impl object_store::ObjectStore for GatedStore {
        async fn put_opts(
            &self,
            location: &object_store::path::Path,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }
        async fn put_multipart_opts(
            &self,
            location: &object_store::path::Path,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }
        async fn get_opts(
            &self,
            location: &object_store::path::Path,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fetched = self.inner.get_opts(location, options).await;
            if self.hold.load(std::sync::atomic::Ordering::SeqCst) {
                self.reached.notify_one();
                self.release.notified().await;
            }
            fetched
        }
        async fn delete(&self, location: &object_store::path::Path) -> object_store::Result<()> {
            self.inner.delete(location).await
        }
        fn list(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.inner.list(prefix)
        }
        async fn list_with_delimiter(
            &self,
            prefix: Option<&object_store::path::Path>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }
        async fn copy(
            &self,
            from: &object_store::path::Path,
            to: &object_store::path::Path,
        ) -> object_store::Result<()> {
            self.inner.copy(from, to).await
        }
        async fn copy_if_not_exists(
            &self,
            from: &object_store::path::Path,
            to: &object_store::path::Path,
        ) -> object_store::Result<()> {
            self.inner.copy_if_not_exists(from, to).await
        }
    }

    impl GatedStore {
        fn gets(&self) -> usize {
            self.gets.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn gated() -> (Arc<GatedStore>, Arc<ObjectActionCache>) {
        let store = Arc::new(GatedStore::default());
        let remote = Arc::new(ObjectActionCache::new(store.clone(), String::new()));
        (store, remote)
    }

    #[tokio::test]
    async fn concurrent_hits_on_one_entry_compare_it_once() {
        let (store, remote) = gated();
        let dir = TempDir::new().unwrap();
        let local = disk(dir.path()).await;
        let cache = Arc::new(TieredActionCache::new(local.clone(), remote.clone()));
        let key = action(1);
        local.put(key, result(key, 1)).await;
        remote.put(&key, &result(key, 1).proto).await.unwrap();
        store.hold.store(true, std::sync::atomic::Ordering::SeqCst);

        let hits: Vec<_> = (0..20)
            .map(|_| {
                let cache = cache.clone();
                tokio::spawn(async move { cache.get(&key).await })
            })
            .collect();
        for hit in hits {
            hit.await.unwrap().unwrap();
        }
        store.reached.notified().await;
        store.hold.store(false, std::sync::atomic::Ordering::SeqCst);
        store.release.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(store.gets(), 1);
    }

    #[tokio::test]
    async fn an_entry_just_written_or_fetched_is_not_compared_again() {
        let (store, remote) = gated();
        let (a, b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let writer = TieredActionCache::new(disk(a.path()).await, remote.clone());
        let key = action(1);
        writer.put(key, result(key, 1)).await;
        writer.get(&key).await.unwrap();

        let reader = TieredActionCache::new(disk(b.path()).await, remote.clone());
        reader.get(&key).await.unwrap();
        let fetched = store.gets();
        reader.get(&key).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            fetched, 1,
            "only the reader's cold read reaches the remote tier"
        );
        assert_eq!(store.gets(), fetched, "nor a hit right after it");
    }

    #[tokio::test]
    async fn a_local_write_during_a_comparison_is_never_replaced_by_it() {
        let (store, remote) = gated();
        let dir = TempDir::new().unwrap();
        let local = disk(dir.path()).await;
        let cache = TieredActionCache::new(local.clone(), remote.clone());
        let key = action(1);
        local.put(key, result(key, 1)).await;
        remote.put(&key, &result(key, 2).proto).await.unwrap();
        store.hold.store(true, std::sync::atomic::Ordering::SeqCst);

        cache.get(&key).await.unwrap();
        store.reached.notified().await;
        store.hold.store(false, std::sync::atomic::Ordering::SeqCst);
        cache.put(key, result(key, 3)).await;
        store.release.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(local.get(&key).await.unwrap().proto.exit_code, 3);
        assert_eq!(cache.get(&key).await.unwrap().proto.exit_code, 3);
    }

    #[tokio::test]
    async fn a_comparison_a_local_write_overtook_replaces_nothing_even_if_the_disk_looks_unchanged()
    {
        let (store, remote) = gated();
        let dir = TempDir::new().unwrap();
        let local = disk(dir.path()).await;
        let cache = TieredActionCache::new(local.clone(), remote.clone());
        let key = action(1);
        local.put(key, result(key, 1)).await;
        remote.put(&key, &result(key, 2).proto).await.unwrap();
        store.hold.store(true, std::sync::atomic::Ordering::SeqCst);

        cache.get(&key).await.unwrap();
        store.reached.notified().await;
        store.hold.store(false, std::sync::atomic::Ordering::SeqCst);
        cache.put(key, result(key, 1)).await;
        store.release.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(
            local.get(&key).await.unwrap().proto.exit_code,
            1,
            "the remote answer read before the write is stale"
        );
        assert_eq!(remote.get(&key).await.unwrap().unwrap().exit_code, 1);
    }
}
