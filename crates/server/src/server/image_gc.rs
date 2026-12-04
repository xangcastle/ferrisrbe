//! Collection of the warm image generations the leader stopped serving.
//!
//! A producer round pushes a new generation of its profile's image and
//! names in its manifest (`previous`) the one it replaced. The chunks the
//! two share are stored once; the rest stayed in the CAS until the S3
//! lifecycle expired them 30 days later, long after any job could pull
//! them: nine tenths of the bucket (12 of 14 TB on 2026-11-08) were chunks
//! no served manifest named.
//!
//! The leader keeps the chunks of the [`KEPT_GENERATIONS`] newest
//! generations of every profile it serves: the served one, which jobs and
//! the next round pull, and the one before it, which a job told about it
//! before the switch may still be pulling. When a profile's served image
//! changes it walks the chain behind them: each older generation loses the
//! chunks no kept generation of any profile holds, then its manifest, so the
//! next walk stops there. A generation pushed before `previous` existed ends
//! the chain and expires as before.
//!
//! The kept generations stay in S3 as long as they are kept, whatever the
//! bucket's lifecycle: [`renew`] resets the age of their objects, which no
//! disk renews since jobs read chunks straight from S3.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use futures::{stream, StreamExt};
use tracing::{info, warn};

use super::snapshot::{ImageChunk, ImageManifest, ImageStore};
use rbe_bes::lease::WarmLeases;
use rbe_bes::warm::WarmProfiles;
use rbe_core::types::DigestInfo;
use rbe_storage::cas::backends::{ObjectStoreBackend, Renewal};
use rbe_storage::cas::{CasBackend, CasError};

/// Generations of each served profile whose chunks are kept, newest first.
pub(crate) const KEPT_GENERATIONS: usize = 2;
/// Chunks deleted at once.
const PARALLEL_DELETES: usize = 16;
/// Generations collected per profile and pass; a longer chain continues on
/// the next pass.
const GENERATIONS_PER_PASS: usize = 32;
/// S3 objects renewed at once.
const PARALLEL_RENEWALS: usize = 16;
/// Lost blobs written back to S3 at once, each streamed from the CAS.
const PARALLEL_REPAIRS: usize = 4;

/// Collects the generations behind the image served for each profile whose
/// served image changed since `collected` last recorded it; a profile whose
/// chain was walked to its end is recorded there. Nothing is deleted while
/// the manifest of a served image cannot be read, since the chunks it holds
/// would not count as live.
pub(crate) async fn collect(
    images: &ImageStore,
    leases: &WarmLeases,
    profiles: &WarmProfiles,
    collected: &mut HashMap<String, String>,
) -> anyhow::Result<()> {
    let served = leases.served();
    if served
        .iter()
        .all(|(profile, p)| collected.get(profile) == Some(&p.image))
    {
        return Ok(());
    }
    let mut live: HashSet<ImageChunk> = HashSet::new();
    let mut behind_kept: HashMap<&str, Option<String>> = HashMap::new();
    for (profile, published) in &served {
        let tenant = tenant_of(profiles, profile);
        let mut next = Some(published.image.clone());
        for depth in 0..KEPT_GENERATIONS {
            let Some(current) = next.take() else {
                break;
            };
            let Some(manifest) = images.manifest(&ImageStore::key(&tenant, &current)).await? else {
                anyhow::ensure!(
                    depth > 0,
                    "the manifest of {current}, served for profile {profile}, is missing"
                );
                break;
            };
            live.extend(manifest.chunks.iter().cloned());
            next = manifest.metadata.get("previous").cloned();
        }
        behind_kept.insert(profile.as_str(), next);
    }
    for (profile, published) in &served {
        if collected.get(profile) == Some(&published.image) {
            continue;
        }
        let tenant = tenant_of(profiles, profile);
        let mut next = behind_kept.remove(profile.as_str()).flatten();
        for _ in 0..GENERATIONS_PER_PASS {
            let Some(current) = next.clone() else {
                break;
            };
            let key = ImageStore::key(&tenant, &current);
            let Some(manifest) = images.manifest(&key).await? else {
                next = None;
                break;
            };
            retire(images, profile, &current, &manifest, &live).await?;
            images.forget(&key).await;
            next = manifest.metadata.get("previous").cloned();
        }
        if next.is_none() {
            collected.insert(profile.clone(), published.image.clone());
        }
    }
    Ok(())
}

/// Renews in S3 what the kept generations of every served profile need,
/// when last written before `cutoff`: their chunks and manifest blobs, and
/// their Action Cache entries with the `latest` alias. Jobs read the chunks
/// straight from S3 through signed URLs, so no disk uses them and the CAS
/// refresh never renews them; and a chunk two generations share is stored
/// once, so its age is that of the generation that first pushed it. Without
/// this, a lifecycle shorter than a profile's life would expire chunks of
/// the image jobs are pulling.
///
/// A blob S3 already lost is written back from the CAS when this replica's
/// disk still holds it. One nobody holds leaves its generation unpullable:
/// when it is the served one, the profile stops serving it, so jobs start
/// cold instead of failing their pull and the next round warms the profile
/// from scratch instead of from a base it cannot pull either.
pub(crate) async fn renew(
    images: &ImageStore,
    s3: &ObjectStoreBackend,
    leases: &WarmLeases,
    profiles: &WarmProfiles,
    cutoff: DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut blobs: HashSet<DigestInfo> = HashSet::new();
    let mut entries: HashSet<DigestInfo> = HashSet::new();
    let mut served_by: HashMap<DigestInfo, Vec<(String, String)>> = HashMap::new();
    for (profile, published) in &leases.served() {
        let tenant = tenant_of(profiles, profile);
        entries.insert(ImageStore::key(&tenant, &format!("warm/{profile}/latest")));
        let mut next = Some(published.image.clone());
        for depth in 0..KEPT_GENERATIONS {
            let Some(current) = next.take() else {
                break;
            };
            let key = ImageStore::key(&tenant, &current);
            let Some((manifest, blob)) = images.manifest_and_blob(&key).await? else {
                break;
            };
            entries.insert(key);
            let mut held = vec![blob];
            for chunk in &manifest.chunks {
                held.push(chunk.digest()?);
            }
            for digest in held {
                blobs.insert(digest);
                if depth == 0 {
                    served_by
                        .entry(digest)
                        .or_default()
                        .push((profile.clone(), current.clone()));
                }
            }
            next = manifest.metadata.get("previous").cloned();
        }
    }
    let renewals = stream::iter(blobs.into_iter().map(|digest| (true, digest)))
        .chain(stream::iter(entries.into_iter().map(|key| (false, key))))
        .map(|(blob, digest)| async move {
            let renewal = if blob {
                s3.renew_if_older(&digest, cutoff)
                    .await
                    .map_err(anyhow::Error::from)
            } else {
                match &images.remote {
                    Some(remote) => remote
                        .renew_if_older(&digest, cutoff)
                        .await
                        .map_err(anyhow::Error::from),
                    None => Ok(Renewal::Fresh),
                }
            };
            (blob, digest, renewal)
        })
        .buffer_unordered(PARALLEL_RENEWALS)
        .collect::<Vec<_>>()
        .await;
    let mut counts = [0u64; 3];
    let mut failed = 0usize;
    let mut lost_blobs = Vec::new();
    for (blob, digest, renewal) in renewals {
        match renewal {
            Ok(Renewal::Fresh) => counts[0] += 1,
            Ok(Renewal::Renewed) => counts[1] += 1,
            Ok(Renewal::Missing) => {
                counts[2] += 1;
                if blob {
                    lost_blobs.push(digest);
                }
            }
            Err(e) => {
                failed += 1;
                warn!("producer jobs: renewing an object of a served image: {e:#}");
            }
        }
    }
    for (outcome, count) in ["fresh", "renewed", "missing"].iter().zip(counts) {
        images.metrics.record_warm_renewed(outcome, count);
    }
    let repairs = stream::iter(lost_blobs)
        .map(|digest| async move { (digest, repair(images, s3, &digest).await) })
        .buffer_unordered(PARALLEL_REPAIRS)
        .collect::<Vec<_>>()
        .await;
    let mut repaired = 0u64;
    let mut lost: Vec<DigestInfo> = Vec::new();
    for (digest, outcome) in repairs {
        match outcome {
            Ok(true) => repaired += 1,
            Ok(false) => lost.push(digest),
            Err(e) => {
                failed += 1;
                warn!(
                    "producer jobs: writing {} back to S3: {e:#}",
                    digest.hash_to_string()
                );
            }
        }
    }
    images.metrics.record_warm_renewed("repaired", repaired);
    images
        .metrics
        .record_warm_renewed("lost", lost.len() as u64);
    let mut withdrawn: HashSet<(String, String)> = HashSet::new();
    for digest in &lost {
        for served in served_by.get(digest).into_iter().flatten() {
            withdrawn.insert(served.clone());
        }
    }
    for (profile, image) in &withdrawn {
        if leases.withdraw(profile, image) {
            warn!("producer jobs: stopped serving {image} for profile {profile}: S3 lost chunks no disk here holds");
        }
    }
    if counts[2] > 0 {
        warn!(
            "producer jobs: {} objects of the served images were missing from S3: {repaired} written back, {} lost",
            counts[2],
            lost.len()
        );
    }
    info!(
        "producer jobs: served images renewed in S3: {} objects older than {cutoff}, {} fresh, {} missing",
        counts[1], counts[0], counts[2]
    );
    anyhow::ensure!(failed == 0, "{failed} objects could not be renewed");
    Ok(())
}

/// Writes `digest` back to S3 from the CAS, whose disk tier may still hold
/// it; returns whether it did. Bytes that do not hash to `digest` are not
/// written.
async fn repair(
    images: &ImageStore,
    s3: &ObjectStoreBackend,
    digest: &DigestInfo,
) -> anyhow::Result<bool> {
    let Some(stream) = images.cas.read_stream(digest, 0, None).await? else {
        return Ok(false);
    };
    match s3.write_stream(digest, stream).await {
        Ok(()) => Ok(true),
        Err(CasError::DigestMismatch { .. }) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The tenant of `profile`, the shared one when the window no longer lists
/// it.
fn tenant_of(profiles: &WarmProfiles, profile: &str) -> String {
    profiles
        .profiles
        .iter()
        .find(|p| p.id == profile)
        .map(|p| p.tenant.clone())
        .unwrap_or_default()
}

/// Deletes from the CAS the chunks of `manifest`, generation `name` of
/// `profile`, that no kept generation holds.
async fn retire(
    images: &ImageStore,
    profile: &str,
    name: &str,
    manifest: &ImageManifest,
    live: &HashSet<ImageChunk>,
) -> anyhow::Result<()> {
    let dead: Vec<ImageChunk> = manifest
        .chunks
        .iter()
        .filter(|chunk| !live.contains(chunk))
        .cloned()
        .collect();
    let kept = manifest.chunks.len() - dead.len();
    let failed = stream::iter(dead.clone())
        .map(|chunk| async move {
            let deleted = match chunk.digest() {
                Ok(digest) => images
                    .cas
                    .delete(&digest)
                    .await
                    .map_err(anyhow::Error::from),
                Err(e) => Err(e),
            };
            if let Err(e) = &deleted {
                warn!(
                    "producer jobs: deleting chunk {} of {name}: {e:#}",
                    chunk.hash
                );
            }
            deleted.is_err()
        })
        .buffer_unordered(PARALLEL_DELETES)
        .fold(
            0usize,
            |failed, one| async move { failed + usize::from(one) },
        )
        .await;
    anyhow::ensure!(
        failed == 0,
        "{failed} chunks of {name} could not be deleted"
    );
    let bytes: u64 = dead.iter().map(|chunk| chunk.size.max(0) as u64).sum();
    images
        .metrics
        .record_warm_collected(profile, dead.len() as u64, bytes, kept as u64);
    info!(
        "producer jobs: collected {name}: {} chunks ({} MB) deleted, {kept} still served",
        dead.len(),
        bytes >> 20
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use chrono::Utc;
    use object_store::memory::InMemory;

    use super::*;
    use rbe_bes::lease::Published;
    use rbe_core::types::DigestInfo;
    use rbe_metrics::Metrics;
    use rbe_proto::build::bazel::remote::execution::v2::{ActionResult, Digest, OutputFile};
    use rbe_storage::cache::action_cache::{CacheActionResult, L1ActionCache};
    use rbe_storage::cas::backends::ObjectStoreBackend;

    fn store() -> ImageStore {
        ImageStore {
            action_cache: Arc::new(L1ActionCache::new(100, Duration::from_secs(3600))),
            remote: None,
            cas: Arc::new(ObjectStoreBackend::new(Arc::new(InMemory::new()), "")),
            metrics: Arc::new(Metrics::new()),
            renewal: None,
        }
    }

    fn chunk(label: &str) -> (DigestInfo, Bytes) {
        let data = Bytes::from(format!("chunk {label}"));
        (DigestInfo::from_bytes(&data), data)
    }

    /// Pushes image `name` holding `chunks`, as `snapshot image push` would.
    async fn push(images: &ImageStore, name: &str, chunks: &[&str], previous: Option<&str>) {
        let mut listed = Vec::new();
        for (index, label) in chunks.iter().enumerate() {
            let (digest, data) = chunk(label);
            images.cas.write(&digest, data).await.unwrap();
            listed.push(serde_json::json!({
                "index": index, "hash": digest.hash_to_string(), "size": digest.size
            }));
        }
        let mut metadata = serde_json::json!({"profile": name.split('/').nth(1).unwrap(), "generation": "1", "commit": "c"});
        if let Some(previous) = previous {
            metadata["previous"] = serde_json::json!(previous);
        }
        let manifest = Bytes::from(
            serde_json::json!({
                "version": 1, "name": name, "created_at": Utc::now().to_rfc3339(),
                "size": 0, "chunk_bytes": 1, "chunks": listed, "metadata": metadata,
            })
            .to_string(),
        );
        let stored = DigestInfo::from_bytes(&manifest);
        images.cas.write(&stored, manifest).await.unwrap();
        let key = ImageStore::key("", name);
        let result = ActionResult {
            output_files: vec![OutputFile {
                path: rbe_bes::lease::IMAGE_MANIFEST_PATH.to_string(),
                digest: Some(Digest {
                    hash: stored.hash_to_string(),
                    size_bytes: stored.size,
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        if let Some(remote) = &images.remote {
            remote.put(&key, &result).await.unwrap();
        }
        images
            .action_cache
            .put(key, CacheActionResult::new(key, result))
            .await;
    }

    /// An image store whose CAS and Action Cache are the S3 tier, with the
    /// raw object store to read objects' ages from.
    fn s3_store() -> (ImageStore, Arc<InMemory>, Arc<ObjectStoreBackend>) {
        let objects = Arc::new(InMemory::new());
        let s3 = Arc::new(ObjectStoreBackend::new(objects.clone(), "ci"));
        let images = ImageStore {
            action_cache: Arc::new(L1ActionCache::new(100, Duration::from_secs(3600))),
            remote: Some(Arc::new(s3.action_cache())),
            cas: s3.clone(),
            metrics: Arc::new(Metrics::new()),
            renewal: None,
        };
        (images, objects, s3)
    }

    async fn age_of(objects: &InMemory, key: String) -> chrono::DateTime<Utc> {
        use object_store::ObjectStore;
        objects
            .head(&object_store::path::Path::from(key))
            .await
            .unwrap()
            .last_modified
    }

    async fn holds(images: &ImageStore, label: &str) -> bool {
        images.cas.contains(&chunk(label).0).await.unwrap()
    }

    async fn recorded(images: &ImageStore, name: &str) -> bool {
        images
            .action_cache
            .get(&ImageStore::key("", name))
            .await
            .is_some()
    }

    fn serving(images: &[(&str, &str)]) -> WarmLeases {
        let leases = WarmLeases::default();
        for (profile, image) in images {
            let published = Published {
                image: image.to_string(),
                commit: "c".to_string(),
                generation: "1".to_string(),
                round: None,
            };
            assert!(leases.restore(profile, published, Utc::now()));
        }
        leases
    }

    #[tokio::test]
    async fn the_generations_behind_the_two_served_ones_lose_the_chunks_only_they_hold() {
        let images = store();
        push(&images, "warm/p/1", &["a", "b", "s"], None).await;
        push(&images, "warm/p/2", &["b", "c", "s"], Some("warm/p/1")).await;
        push(&images, "warm/p/3", &["c", "d"], Some("warm/p/2")).await;
        push(&images, "warm/p/4", &["d", "e"], Some("warm/p/3")).await;
        push(&images, "warm/q/1", &["s", "x"], None).await;
        let profiles = WarmProfiles::default();
        let mut collected = HashMap::new();

        let leases = serving(&[("p", "warm/p/4"), ("q", "warm/q/1")]);
        collect(&images, &leases, &profiles, &mut collected)
            .await
            .unwrap();
        for gone in ["a", "b"] {
            assert!(
                !holds(&images, gone).await,
                "{gone} was only in collected generations"
            );
        }
        for kept in ["s", "c", "d", "e", "x"] {
            assert!(
                holds(&images, kept).await,
                "{kept} is held by a served generation"
            );
        }
        assert!(!recorded(&images, "warm/p/1").await);
        assert!(!recorded(&images, "warm/p/2").await);
        assert!(recorded(&images, "warm/p/3").await);
        assert!(recorded(&images, "warm/q/1").await);
        assert_eq!(collected.get("p").map(String::as_str), Some("warm/p/4"));
        assert_eq!(collected.get("q").map(String::as_str), Some("warm/q/1"));

        push(&images, "warm/p/5", &["e", "f"], Some("warm/p/4")).await;
        let leases = serving(&[("p", "warm/p/5"), ("q", "warm/q/1")]);
        collect(&images, &leases, &profiles, &mut collected)
            .await
            .unwrap();
        assert!(
            !holds(&images, "c").await,
            "generation 3 is behind the kept ones now"
        );
        assert!(holds(&images, "d").await, "generation 4 is still kept");
        assert!(!recorded(&images, "warm/p/3").await);
        assert!(recorded(&images, "warm/p/4").await);
        assert_eq!(collected.get("p").map(String::as_str), Some("warm/p/5"));
    }

    #[tokio::test]
    async fn the_kept_generations_and_the_alias_are_renewed_and_the_rest_left_to_expire() {
        let (images, objects, s3) = s3_store();
        push(&images, "warm/p/1", &["a", "s"], None).await;
        push(&images, "warm/p/2", &["s", "b"], Some("warm/p/1")).await;
        push(&images, "warm/p/3", &["s", "c"], Some("warm/p/2")).await;
        push(&images, "warm/p/latest", &["s", "c"], Some("warm/p/2")).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let cutoff = Utc::now();
        let leases = serving(&[("p", "warm/p/3")]);

        renew(&images, &s3, &leases, &WarmProfiles::default(), cutoff)
            .await
            .unwrap();
        let chunk_age = |label: &str| {
            age_of(
                &objects,
                format!("ci/cas/{}", chunk(label).0.hash_to_string()),
            )
        };
        let entry_age = |name: &str| {
            age_of(
                &objects,
                format!("ci/ac/{}", ImageStore::key("", name).hash_to_string()),
            )
        };
        for kept in ["s", "b", "c"] {
            assert!(
                chunk_age(kept).await >= cutoff,
                "{kept} is in a kept generation"
            );
        }
        assert!(chunk_age("a").await < cutoff, "a is only in generation 1");
        for name in ["warm/p/3", "warm/p/2", "warm/p/latest"] {
            assert!(entry_age(name).await >= cutoff, "{name} is kept");
        }
        assert!(entry_age("warm/p/1").await < cutoff);
        let manifest = images
            .manifest_and_blob(&ImageStore::key("", "warm/p/3"))
            .await
            .unwrap()
            .unwrap()
            .1;
        assert!(age_of(&objects, format!("ci/cas/{}", manifest.hash_to_string())).await >= cutoff);

        let renewed_at = chunk_age("s").await;
        renew(&images, &s3, &leases, &WarmProfiles::default(), cutoff)
            .await
            .unwrap();
        assert_eq!(
            chunk_age("s").await,
            renewed_at,
            "fresh objects are left as they are"
        );
    }

    #[tokio::test]
    async fn a_chunk_s3_lost_is_written_back_from_disk_and_a_served_image_nobody_holds_stops_being_served(
    ) {
        use object_store::ObjectStore;
        use rbe_storage::cas::backends::{DiskBackend, TieredBackend};
        let objects = Arc::new(InMemory::new());
        let s3 = Arc::new(ObjectStoreBackend::new(objects.clone(), "ci"));
        let root = tempfile::TempDir::new().unwrap();
        let disk = Arc::new(DiskBackend::new(root.path()).await.unwrap());
        let images = ImageStore {
            action_cache: Arc::new(L1ActionCache::new(100, Duration::from_secs(3600))),
            remote: Some(Arc::new(s3.action_cache())),
            cas: Arc::new(TieredBackend::new(disk.clone(), s3.clone())),
            metrics: Arc::new(Metrics::new()),
            renewal: None,
        };
        push(&images, "warm/p/1", &["a", "s"], None).await;
        push(&images, "warm/p/2", &["s", "b"], Some("warm/p/1")).await;
        push(&images, "warm/q/1", &["x", "gone"], None).await;
        let s3_key = |label: &str| {
            object_store::path::Path::from(format!("ci/cas/{}", chunk(label).0.hash_to_string()))
        };
        objects.delete(&s3_key("b")).await.unwrap();
        objects.delete(&s3_key("a")).await.unwrap();
        objects.delete(&s3_key("gone")).await.unwrap();
        disk.delete(&chunk("a").0).await.unwrap();
        disk.delete(&chunk("gone").0).await.unwrap();
        let leases = serving(&[("p", "warm/p/2"), ("q", "warm/q/1")]);

        renew(&images, &s3, &leases, &WarmProfiles::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            objects.head(&s3_key("b")).await.is_ok(),
            "b was on disk, so S3 has it again"
        );
        let served: Vec<String> = leases.served().into_iter().map(|(p, _)| p).collect();
        assert_eq!(
            served,
            vec!["p".to_string()],
            "a is lost but only the kept generation behind the served one held it; gone was in q's served image"
        );
    }

    #[tokio::test]
    async fn nothing_is_collected_while_a_served_manifest_cannot_be_read() {
        let images = store();
        push(&images, "warm/q/0", &["y"], None).await;
        push(&images, "warm/q/1", &["z"], Some("warm/q/0")).await;
        push(&images, "warm/q/2", &["z"], Some("warm/q/1")).await;
        let leases = serving(&[("p", "warm/p/9"), ("q", "warm/q/2")]);
        let mut collected = HashMap::new();
        let outcome = collect(&images, &leases, &WarmProfiles::default(), &mut collected).await;
        assert!(outcome.is_err(), "the served warm/p/9 was never pushed");
        assert!(holds(&images, "y").await);
        assert!(recorded(&images, "warm/q/0").await);
        assert!(collected.is_empty());
    }
}
