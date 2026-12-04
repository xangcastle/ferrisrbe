//! Finished builds in S3, under `<prefix>bes/archive/<invocation_id>/`.
//!
//! The leader uploads every build's directory once it is written out. A
//! replica that starts on an empty disk fetches them all before it loads
//! (see [`Archive::bootstrap`]); a follower fetches one it could not follow
//! from the journal. The bucket's lifecycle rule expires them with the
//! retention; until then a build past this replica's retention is skipped by
//! the upload time of its summary, without downloading it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, PutPayload, WriteMultipart};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{info, warn};

use crate::config::BesConfig;
use crate::storage::BesStorage;

/// Above this, a file goes up as a multipart upload.
const SINGLE_PUT_MAX_BYTES: usize = 8 << 20;

/// S3 copy of the finished builds.
pub struct Archive {
    store: Arc<dyn ObjectStore>,
    /// `<prefix>bes/archive/`.
    root: String,
    config: BesConfig,
}

impl Archive {
    pub fn new(store: Arc<dyn ObjectStore>, prefix: &str, config: BesConfig) -> Self {
        Self {
            store,
            root: format!("{prefix}bes/archive/"),
            config,
        }
    }

    fn key(&self, invocation_id: &str, file: &str) -> ObjectPath {
        ObjectPath::from(format!("{}{invocation_id}/{file}", self.root))
    }

    /// Uploads every file of a build's directory but the dotfiles, which
    /// are this replica's own bookkeeping.
    pub async fn upload(&self, invocation_id: &str) -> anyhow::Result<u64> {
        let dir = self.config.invocation_dir(invocation_id);
        let mut entries = fs::read_dir(&dir)
            .await
            .with_context(|| format!("reading {}", dir.display()))?;
        let mut bytes = 0u64;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !entry.file_type().await?.is_file() {
                continue;
            }
            bytes += self
                .put_file(&entry.path(), &self.key(invocation_id, &name))
                .await?;
        }
        Ok(bytes)
    }

    /// Streams a file up in parts of [`SINGLE_PUT_MAX_BYTES`], so memory
    /// stays bounded whatever its size.
    async fn put_file(&self, path: &Path, key: &ObjectPath) -> anyhow::Result<u64> {
        let mut file = fs::File::open(path).await?;
        let len = file.metadata().await?.len();
        if len <= SINGLE_PUT_MAX_BYTES as u64 {
            let mut data = Vec::with_capacity(len as usize);
            file.read_to_end(&mut data).await?;
            self.store.put(key, PutPayload::from(data)).await?;
            return Ok(len);
        }
        let mut writer = WriteMultipart::new(self.store.put_multipart(key).await?);
        let mut chunk = vec![0u8; SINGLE_PUT_MAX_BYTES];
        loop {
            let mut filled = 0;
            while filled < chunk.len() {
                let n = file.read(&mut chunk[filled..]).await?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            writer.wait_for_capacity(2).await?;
            writer.write(&chunk[..filled]);
        }
        writer.finish().await?;
        Ok(len)
    }

    /// Copies an archived build into its directory, replacing what is there.
    /// `false` when the archive does not hold it.
    pub async fn fetch(&self, invocation_id: &str) -> anyhow::Result<bool> {
        let prefix = ObjectPath::from(format!("{}{invocation_id}", self.root));
        let objects: Vec<_> = self.store.list(Some(&prefix)).try_collect().await?;
        if objects.is_empty() {
            return Ok(false);
        }
        let dir = self.config.invocation_dir(invocation_id);
        fs::create_dir_all(&dir).await?;
        for object in objects {
            let Some(name) = object.location.filename() else {
                continue;
            };
            let tmp = dir.join(format!(".{name}.fetch"));
            let mut out = fs::File::create(&tmp).await?;
            let mut body = self.store.get(&object.location).await?.into_stream();
            while let Some(chunk) = body.next().await {
                out.write_all(&chunk?).await?;
            }
            out.flush().await?;
            fs::rename(&tmp, dir.join(name)).await?;
        }
        Ok(true)
    }

    /// Whether the build's summary went up before `cutoff`, which puts its
    /// end before it too. `false` when there is no cutoff or no summary.
    pub async fn uploaded_before(
        &self,
        invocation_id: &str,
        cutoff: Option<DateTime<Utc>>,
    ) -> anyhow::Result<bool> {
        let Some(cutoff) = cutoff else {
            return Ok(false);
        };
        match self
            .store
            .head(&self.key(invocation_id, "summary.json"))
            .await
        {
            Ok(meta) => Ok(meta.last_modified < cutoff),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Ids of every archived build.
    pub async fn archived(&self) -> anyhow::Result<HashSet<String>> {
        let root = ObjectPath::from(self.root.trim_end_matches('/'));
        let listing = self.store.list_with_delimiter(Some(&root)).await?;
        Ok(listing
            .common_prefixes
            .iter()
            .filter_map(|p| p.filename().map(str::to_string))
            .collect())
    }

    /// Ids of the builds in the local data directory.
    async fn local(&self) -> anyhow::Result<Vec<String>> {
        let mut ids = Vec::new();
        let mut entries = fs::read_dir(&self.config.data_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if self.config.is_invocation_dir(&path) {
                if let Some(id) = path.file_name().and_then(|n| n.to_str()) {
                    ids.push(id.to_string());
                }
            }
        }
        Ok(ids)
    }

    /// On a data directory without builds, fetches every archived build
    /// within `max_retention_days` and rebuilds the global histories from
    /// them, before the storage loads. Returns how many builds it fetched;
    /// `0` when the disk had builds.
    pub async fn bootstrap(&self, concurrency: usize) -> anyhow::Result<usize> {
        if !self.local().await?.is_empty() {
            return Ok(0);
        }
        let started = Instant::now();
        let archived: Vec<String> = self.archived().await?.into_iter().collect();
        if archived.is_empty() {
            return Ok(0);
        }
        info!(
            "BES bootstrap: fetching {} archived builds into an empty disk",
            archived.len()
        );
        let cutoff = self
            .config
            .max_retention_days
            .map(|days| Utc::now() - chrono::Duration::days(i64::from(days)));
        let fetched: Vec<String> = futures::stream::iter(archived)
            .map(|id| async move {
                match self.uploaded_before(&id, cutoff).await {
                    Ok(true) => return None,
                    Ok(false) => {}
                    Err(e) => warn!("BES bootstrap: dating {} failed: {}", id, e),
                }
                match self.fetch(&id).await {
                    Ok(true) => Some(id),
                    Ok(false) => None,
                    Err(e) => {
                        warn!("BES bootstrap: fetching {} failed: {}", id, e);
                        None
                    }
                }
            })
            .buffer_unordered(concurrency.max(1))
            .filter_map(|id| async move { id })
            .collect()
            .await;
        let mut targets = fs::File::create(self.config.targets_path()).await?;
        let mut tests = fs::File::create(self.config.tests_path()).await?;
        for id in &fetched {
            for (path, out) in [
                (self.config.invocation_targets_path(id), &mut targets),
                (self.config.invocation_tests_path(id), &mut tests),
            ] {
                if let Ok(mut file) = fs::File::open(&path).await {
                    tokio::io::copy(&mut file, out).await?;
                }
            }
        }
        info!(
            "BES bootstrap: {} builds fetched in {:?}",
            fetched.len(),
            started.elapsed()
        );
        Ok(fetched.len())
    }

    /// Uploads the finished builds of the local disk the archive lacks. Runs
    /// on every replica whatever its role: after a cutover the replica that
    /// holds the history may well not be the one leading. Builds from before
    /// per-build test files get theirs from the global test history.
    pub async fn backfill(&self, storage: &BesStorage, concurrency: usize) -> anyhow::Result<()> {
        let started = Instant::now();
        let archived = self.archived().await?;
        let missing: Vec<String> = self
            .local()
            .await?
            .into_iter()
            .filter(|id| !archived.contains(id) && storage.is_finished_on_disk(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        info!(
            "BES archive backfill: {} finished builds to upload ({} already archived)",
            missing.len(),
            archived.len()
        );
        self.split_global_tests(&missing).await?;
        let mut uploaded = 0usize;
        let mut bytes = 0u64;
        let mut stream = futures::stream::iter(missing)
            .map(|id| async move { (self.upload(&id).await, id) })
            .buffer_unordered(concurrency.max(1));
        while let Some((result, id)) = stream.next().await {
            match result {
                Ok(n) => {
                    uploaded += 1;
                    bytes += n;
                }
                Err(e) => warn!("BES archive backfill: uploading {} failed: {}", id, e),
            }
        }
        info!(
            "BES archive backfill done in {:?}: {} builds ({} bytes)",
            started.elapsed(),
            uploaded,
            bytes
        );
        Ok(())
    }

    /// Writes the per-build `tests.jsonl` of the builds in `ids` that lack
    /// one, from the global test history.
    async fn split_global_tests(&self, ids: &[String]) -> anyhow::Result<()> {
        let lacking: HashSet<&str> = ids
            .iter()
            .filter(|id| !self.config.invocation_tests_path(id).exists())
            .map(String::as_str)
            .collect();
        if lacking.is_empty() {
            return Ok(());
        }
        let global = match fs::read_to_string(self.config.tests_path()).await {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let mut per_build: HashMap<&str, String> =
            lacking.iter().map(|id| (*id, String::new())).collect();
        for line in global.lines() {
            let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(out) = record["invocation_id"]
                .as_str()
                .and_then(|id| per_build.get_mut(id))
            {
                out.push_str(line);
                out.push('\n');
            }
        }
        for (id, records) in per_build {
            fs::write(self.config.invocation_tests_path(id), records).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;

    fn config(dir: &Path) -> BesConfig {
        BesConfig {
            data_dir: dir.to_path_buf(),
            ..BesConfig::from_env()
        }
    }

    const ID: &str = "0b5d6c2e-58c8-4b1f-9b2a-6e1f2f0a9d11";

    #[tokio::test]
    async fn an_uploaded_build_bootstraps_an_empty_disk() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let leader = tempfile::tempdir().unwrap();
        let archive = Archive::new(store.clone(), "prod/", config(leader.path()));
        let dir = leader.path().join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("summary.json"), "{}").unwrap();
        std::fs::write(dir.join("targets.jsonl"), "{\"label\":\"//a\"}\n").unwrap();
        std::fs::write(dir.join("tests.jsonl"), "{\"label\":\"//t\"}\n").unwrap();
        std::fs::write(dir.join(".bes-seq"), "7").unwrap();
        archive.upload(ID).await.unwrap();
        assert_eq!(
            archive.archived().await.unwrap(),
            HashSet::from([ID.to_string()])
        );

        let standby = tempfile::tempdir().unwrap();
        let fresh = Archive::new(store, "prod/", config(standby.path()));
        assert_eq!(fresh.bootstrap(4).await.unwrap(), 1);
        let copy = standby.path().join(ID);
        assert!(copy.join("summary.json").exists());
        assert!(!copy.join(".bes-seq").exists());
        assert_eq!(
            std::fs::read_to_string(standby.path().join("targets.jsonl")).unwrap(),
            "{\"label\":\"//a\"}\n"
        );
        assert_eq!(
            std::fs::read_to_string(standby.path().join("tests.jsonl")).unwrap(),
            "{\"label\":\"//t\"}\n"
        );
        assert_eq!(
            fresh.bootstrap(4).await.unwrap(),
            0,
            "a disk with builds is left alone"
        );
    }

    #[tokio::test]
    async fn a_large_file_goes_up_in_parts() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let disk = tempfile::tempdir().unwrap();
        let archive = Archive::new(store.clone(), "", config(disk.path()));
        let dir = disk.path().join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        let events = vec![b'x'; SINGLE_PUT_MAX_BYTES * 2 + 5];
        std::fs::write(dir.join("events.jsonl"), &events).unwrap();
        assert_eq!(archive.upload(ID).await.unwrap(), events.len() as u64);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(archive.fetch(ID).await.unwrap());
        assert_eq!(std::fs::read(dir.join("events.jsonl")).unwrap(), events);
    }

    #[tokio::test]
    async fn backfill_splits_the_global_test_history() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let disk = tempfile::tempdir().unwrap();
        let config = config(disk.path());
        let dir = disk.path().join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("summary.json"),
            format!("{{\"invocation_id\":\"{ID}\"}}"),
        )
        .unwrap();
        std::fs::write(
            config.tests_path(),
            format!(
                "{{\"label\":\"//t\",\"invocation_id\":\"{ID}\"}}\n{{\"label\":\"//u\",\"invocation_id\":\"other\"}}\n"
            ),
        )
        .unwrap();
        let storage = BesStorage::new(config.clone()).await.unwrap();
        let archive = Archive::new(store, "", config.clone());
        archive.backfill(&storage, 2).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(config.invocation_tests_path(ID)).unwrap(),
            format!("{{\"label\":\"//t\",\"invocation_id\":\"{ID}\"}}\n")
        );
        assert!(archive.archived().await.unwrap().contains(ID));
    }
}
