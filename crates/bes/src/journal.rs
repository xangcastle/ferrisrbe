//! The BES journal: every build event stream, written to S3 before Bazel's
//! acknowledgement and replayed by the standby replicas.
//!
//! Bazel resends exactly the events it has not seen acknowledged, so the
//! leader acknowledges an event only once the segment holding it is in S3:
//! whichever replica leads next finds every acknowledged event either
//! already applied or in the journal. A segment is the batch of one stream
//! since its previous flush. Under `<prefix>bes/`:
//!
//! ```text
//! segments/<invocation>/<first seq>-<unix ms>-<writer>   the events
//! log/<unix ms>-<writer>/<invocation>/<first seq>         an empty marker
//! log/<unix ms>-<writer>/<invocation>/archived            build archived
//! ```
//!
//! Markers sort by time, so a follower lists only what is new; segments sort
//! by sequence within their invocation, so any replica can rebuild one
//! invocation from its first event.
//!
//! Every replica applies each event of an invocation once and in sequence
//! order, whether it came from a live stream or from S3. A [`Cursor`] tracks
//! the next sequence number to apply and the next one not yet durable; an
//! event applied here but lost before its flush is journaled again when
//! Bazel resends it. The in-memory state of a running build dies with its
//! process, so a replica that finds one it did not see start discards what
//! is on disk and rebuilds it from its segments.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use dashmap::DashMap;
use futures::TryStreamExt;
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, PutPayload};
use prost::Message;
use tokio::fs;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::archive::Archive;
use crate::service::{apply_event, journaled_tenant};
use crate::storage::{BesStorage, LeaderAnnex};
use rbe_proto::google::devtools::build::v1::{
    OrderedBuildEvent, PublishBuildToolEventStreamRequest,
};

const ENTRY_EVENT: u8 = 1;
const ENTRY_ANNEX: u8 = 2;

/// How far behind its newest marker a follower lists again: a segment whose
/// PUT finished after a later one still has an earlier key.
const RELIST_WINDOW: Duration = Duration::from_secs(120);

/// A cursor untouched this long is dropped from memory; its file remains.
const CURSOR_IDLE: Duration = Duration::from_secs(3600);

const SEQ_FILE: &str = ".bes-seq";

/// Rounds of [`Journal::sync_archive`] that may fail to import one build
/// before it stops trying.
const IMPORT_ATTEMPTS: u32 = 3;

/// What became of an archived build a replica tried to take in.
#[derive(Debug, PartialEq, Eq)]
enum Intake {
    /// It is on disk, finished.
    Taken,
    /// It never will be: missing from the archive or past the retention.
    Never,
    /// This attempt failed; another may not.
    Failed,
}

/// What [`Journal::sync_archive`] remembers between rounds.
#[derive(Debug, Default)]
pub struct ArchiveSync {
    /// Builds it will not import: missing from the archive, past the
    /// retention, or failed [`IMPORT_ATTEMPTS`] times.
    pub skipped: HashSet<String>,
    failures: HashMap<String, u32>,
}
const POSITION_FILE: &str = ".journal-position";

/// Sequence numbers of one invocation on this replica.
#[derive(Debug)]
struct Cursor {
    /// Next sequence number to apply to the storage.
    applied: i64,
    /// Next sequence number not yet in S3.
    durable: i64,
    touched: Instant,
}

/// What [`Journal::offer`] did with a live event.
#[derive(Debug, PartialEq, Eq)]
pub enum Offer {
    /// Already in S3: acknowledge it.
    Durable,
    /// Applied now or earlier, not yet in S3: journal it, then acknowledge.
    Journal,
    /// Earlier events are missing here.
    Gap,
}

/// One decoded segment entry.
#[derive(Debug, PartialEq)]
pub enum Entry {
    Event(Box<PublishBuildToolEventStreamRequest>),
    Annex(LeaderAnnex),
}

/// Appends one entry to a segment body.
pub fn encode_entry(entry: &Entry, out: &mut BytesMut) {
    let (tag, body) = match entry {
        Entry::Event(request) => (ENTRY_EVENT, request.encode_to_vec()),
        Entry::Annex(annex) => (ENTRY_ANNEX, serde_json::to_vec(annex).unwrap_or_default()),
    };
    out.put_u8(tag);
    prost::encoding::encode_varint(body.len() as u64, out);
    out.put_slice(&body);
}

/// The entries of a segment body; stops at the first malformed one.
pub fn decode_entries(mut data: Bytes) -> Vec<Entry> {
    let mut entries = Vec::new();
    while data.has_remaining() {
        let tag = data.get_u8();
        let Ok(len) = prost::encoding::decode_varint(&mut data) else {
            break;
        };
        let len = len as usize;
        if len > data.remaining() {
            break;
        }
        let body = data.split_to(len);
        let entry = match tag {
            ENTRY_EVENT => PublishBuildToolEventStreamRequest::decode(body)
                .map(|request| Entry::Event(Box::new(request)))
                .ok(),
            ENTRY_ANNEX => serde_json::from_slice(&body).map(Entry::Annex).ok(),
            _ => None,
        };
        match entry {
            Some(entry) => entries.push(entry),
            None => break,
        }
    }
    entries
}

/// A marker of the log, parsed from its key relative to `log/`.
#[derive(Debug, PartialEq)]
struct Marker {
    millis: u64,
    writer: String,
    invocation_id: String,
    /// `None` for an archive marker.
    first: Option<i64>,
}

impl Marker {
    fn parse(relative: &str) -> Option<Self> {
        let mut parts = relative.split('/');
        let (millis, writer) = parts.next()?.split_once('-')?;
        let invocation_id = parts.next()?.to_string();
        let first = match parts.next()? {
            "archived" => None,
            seq => Some(seq.parse().ok()?),
        };
        Some(Self {
            millis: millis.parse().ok()?,
            writer: writer.to_string(),
            invocation_id,
            first,
        })
    }

    /// The segment's key relative to `segments/`.
    fn segment(&self, first: i64) -> String {
        segment_key(&self.invocation_id, first, self.millis, &self.writer)
    }
}

fn segment_key(invocation_id: &str, first: i64, millis: u64, writer: &str) -> String {
    format!("{invocation_id}/{first:010}-{millis:013}-{writer}")
}

/// The first sequence number of a segment, from its file name.
fn segment_first(name: &str) -> Option<i64> {
    name.split('-').next()?.parse().ok()
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn marker_millis(relative: &str) -> u64 {
    relative
        .get(..13)
        .and_then(|m| m.parse().ok())
        .unwrap_or_default()
}

/// What the follower has read of the log.
#[derive(Debug, Default)]
struct FollowState {
    /// Newest marker read, relative to `log/`.
    newest: Option<String>,
    /// Markers read within [`RELIST_WINDOW`] of `newest`.
    seen: BTreeSet<String>,
}

/// The journal of this replica: its writer, its follower and the cursors
/// both share.
pub struct Journal {
    store: Arc<dyn ObjectStore>,
    /// `<prefix>bes/log/`.
    log: String,
    /// `<prefix>bes/segments/`.
    segments: String,
    /// This process: its own segments are already applied here.
    writer: String,
    storage: BesStorage,
    archive: Arc<Archive>,
    cursors: DashMap<String, Arc<Mutex<Cursor>>>,
    /// Serializes cursor creation, which may discard files.
    opening: Mutex<()>,
    follow: Mutex<FollowState>,
}

impl Journal {
    /// `writer` names this process in its keys: the pod name plus a random
    /// suffix, so a restarted container replays what its predecessor wrote.
    pub fn new(
        store: Arc<dyn ObjectStore>,
        prefix: &str,
        writer: &str,
        storage: BesStorage,
        archive: Arc<Archive>,
    ) -> Self {
        let writer = format!(
            "{}.{:08x}",
            writer.replace(['/', '-'], "_"),
            fastrand::u32(..)
        );
        Self {
            store,
            log: format!("{prefix}bes/log/"),
            segments: format!("{prefix}bes/segments/"),
            writer,
            storage,
            archive,
            cursors: DashMap::new(),
            opening: Mutex::new(()),
            follow: Mutex::new(FollowState::default()),
        }
    }

    fn seq_path(&self, invocation_id: &str) -> PathBuf {
        self.storage
            .config()
            .invocation_dir(invocation_id)
            .join(SEQ_FILE)
    }

    fn position_path(&self) -> PathBuf {
        self.storage.config().data_dir.join(POSITION_FILE)
    }

    /// The cursor of an invocation. A build finished on disk takes no more
    /// events. One running here that this process has no state for is
    /// discarded, to be rebuilt from its segments; what S3 already holds of
    /// it is read back from its `.bes-seq`.
    async fn cursor(&self, invocation_id: &str) -> Arc<Mutex<Cursor>> {
        if let Some(cursor) = self.cursors.get(invocation_id) {
            return cursor.clone();
        }
        let _opening = self.opening.lock().await;
        if let Some(cursor) = self.cursors.get(invocation_id) {
            return cursor.clone();
        }
        let (applied, durable) = if self.storage.is_finished_on_disk(invocation_id) {
            (i64::MAX, i64::MAX)
        } else {
            let durable = match fs::read_to_string(self.seq_path(invocation_id)).await {
                Ok(text) => text.trim().parse().unwrap_or(1),
                Err(_) => 1,
            };
            if self.storage.has_live_state(invocation_id) {
                (durable, durable)
            } else {
                if self.storage.config().invocation_dir(invocation_id).exists() {
                    info!(
                        "BES journal: rebuilding {} from its segments; this process did not see it start",
                        invocation_id
                    );
                    if let Err(e) = self.storage.discard_partial(invocation_id).await {
                        warn!("BES journal: discarding {} failed: {}", invocation_id, e);
                    }
                }
                (1, durable)
            }
        };
        let cursor = Arc::new(Mutex::new(Cursor {
            applied,
            durable,
            touched: Instant::now(),
        }));
        self.cursors
            .insert(invocation_id.to_string(), cursor.clone());
        cursor
    }

    async fn save_cursor(&self, invocation_id: &str, cursor: &Cursor) {
        if cursor.durable == i64::MAX {
            return;
        }
        let path = self.seq_path(invocation_id);
        if path.parent().is_some_and(|dir| dir.exists()) {
            if let Err(e) = fs::write(&path, cursor.durable.to_string()).await {
                warn!(
                    "Failed to save the journal cursor of {}: {}",
                    invocation_id, e
                );
            }
        }
    }

    /// Applies one entry if it is the next one; `false` past a gap.
    async fn apply_entry(&self, invocation_id: &str, cursor: &mut Cursor, entry: Entry) -> bool {
        match entry {
            Entry::Annex(annex) => {
                if cursor.applied != i64::MAX {
                    self.storage.put_annex(invocation_id, annex);
                }
                true
            }
            Entry::Event(request) => {
                let Some(event) = request.ordered_build_event else {
                    return true;
                };
                let seq = event.sequence_number;
                if seq > cursor.applied {
                    return false;
                }
                if seq == cursor.applied {
                    let tenant = journaled_tenant(&request.project_id);
                    if let Err(owner) = self.storage.claim_tenant(invocation_id, &tenant).await {
                        warn!(
                            "BES journal: {} is journaled for tenant {} but held for {:?}",
                            invocation_id, tenant, owner
                        );
                    }
                    apply_event(&self.storage, invocation_id, &event).await;
                    cursor.applied += 1;
                }
                cursor.durable = cursor.durable.max(seq + 1);
                true
            }
        }
    }

    /// Takes a live event of the leader's stream: applies it if it is the
    /// next one, and says whether it still has to be journaled.
    pub async fn offer(&self, invocation_id: &str, event: &OrderedBuildEvent) -> Offer {
        let cursor = self.cursor(invocation_id).await;
        let mut cursor = cursor.lock().await;
        cursor.touched = Instant::now();
        let seq = event.sequence_number;
        if seq > cursor.applied {
            return Offer::Gap;
        }
        if seq == cursor.applied {
            apply_event(&self.storage, invocation_id, event).await;
            cursor.applied += 1;
        }
        if seq < cursor.durable {
            Offer::Durable
        } else {
            Offer::Journal
        }
    }

    /// Applies what the segments of an invocation hold past what this
    /// replica applied. Returns how many events it applied.
    pub async fn fill(&self, invocation_id: &str) -> anyhow::Result<usize> {
        let cursor = self.cursor(invocation_id).await;
        let mut cursor = cursor.lock().await;
        self.fill_locked(invocation_id, &mut cursor).await
    }

    /// Applies the segments from the one holding the next event on, so a
    /// build stopped at a gap reads one segment per retry rather than every
    /// segment before the gap.
    async fn fill_locked(&self, invocation_id: &str, cursor: &mut Cursor) -> anyhow::Result<usize> {
        if cursor.applied == i64::MAX {
            return Ok(0);
        }
        let started = Instant::now();
        let from = cursor.applied;
        let prefix = ObjectPath::from(format!("{}{invocation_id}", self.segments));
        let mut keys: Vec<(i64, ObjectPath)> = self
            .store
            .list(Some(&prefix))
            .try_filter_map(|meta| async move {
                Ok(meta
                    .location
                    .filename()
                    .and_then(segment_first)
                    .map(|first| (first, meta.location.clone())))
            })
            .try_collect()
            .await?;
        keys.sort();
        let resume = keys
            .partition_point(|(first, _)| *first <= cursor.applied)
            .saturating_sub(1);
        for (first, key) in keys.into_iter().skip(resume) {
            if first > cursor.applied {
                break;
            }
            let body = self.store.get(&key).await?.bytes().await?;
            for entry in decode_entries(body) {
                if !self.apply_entry(invocation_id, cursor, entry).await {
                    break;
                }
            }
        }
        self.save_cursor(invocation_id, cursor).await;
        let applied = (cursor.applied - from) as usize;
        if applied > 0 {
            info!(
                "BES journal: {} events of {} applied from its segments in {:?}",
                applied,
                invocation_id,
                started.elapsed()
            );
        }
        Ok(applied)
    }

    /// Writes one segment of a live stream, then its marker, and marks it
    /// durable.
    pub async fn write(
        &self,
        invocation_id: &str,
        first: i64,
        last: i64,
        body: Bytes,
    ) -> object_store::Result<()> {
        let millis = now_millis();
        let segment = ObjectPath::from(format!(
            "{}{}",
            self.segments,
            segment_key(invocation_id, first, millis, &self.writer)
        ));
        self.store.put(&segment, PutPayload::from(body)).await?;
        let marker = ObjectPath::from(format!(
            "{}{millis:013}-{}/{invocation_id}/{first:010}",
            self.log, self.writer
        ));
        self.store
            .put(&marker, PutPayload::from_static(b""))
            .await?;
        let cursor = self.cursor(invocation_id).await;
        let mut cursor = cursor.lock().await;
        cursor.durable = cursor.durable.max(last + 1);
        self.save_cursor(invocation_id, &cursor).await;
        Ok(())
    }

    /// Writes the marker telling the followers a build is archived.
    pub async fn write_archived(&self, invocation_id: &str) -> object_store::Result<()> {
        let key = ObjectPath::from(format!(
            "{}{:013}-{}/{invocation_id}/archived",
            self.log,
            now_millis(),
            self.writer
        ));
        self.store.put(&key, PutPayload::from_static(b"")).await?;
        Ok(())
    }

    /// Starts following from the saved position. Without one, a disk that
    /// was just bootstrapped reads the whole log (only its unfinished builds
    /// are replayed); any other starts a window back from now.
    pub async fn resume(&self, bootstrapped: bool) {
        let mut follow = self.follow.lock().await;
        follow.newest = match fs::read_to_string(self.position_path()).await {
            Ok(position) => Some(position.trim().to_string()),
            Err(_) if bootstrapped => None,
            Err(_) => Some(format!("{:013}", now_millis())),
        };
        info!(
            "BES journal: following {} from {}",
            self.log,
            follow.newest.as_deref().unwrap_or("the beginning")
        );
    }

    /// Applies every segment the other writers wrote since the last round.
    /// Returns how many events it applied.
    pub async fn catch_up(&self) -> anyhow::Result<usize> {
        let mut follow = self.follow.lock().await;
        let root = ObjectPath::from(self.log.trim_end_matches('/'));
        let window = RELIST_WINDOW.as_millis() as u64;
        let listing = match &follow.newest {
            Some(newest) => {
                let offset = ObjectPath::from(format!(
                    "{}{:013}",
                    self.log,
                    marker_millis(newest).saturating_sub(window)
                ));
                self.store.list_with_offset(Some(&root), &offset)
            }
            None => self.store.list(Some(&root)),
        };
        let mut relatives: Vec<String> = listing
            .map_ok(|meta| {
                meta.location
                    .as_ref()
                    .strip_prefix(&self.log)
                    .unwrap_or_default()
                    .to_string()
            })
            .try_collect()
            .await?;
        relatives.retain(|relative| !follow.seen.contains(relative));
        let mut by_invocation: BTreeMap<String, Vec<(Marker, String)>> = BTreeMap::new();
        for relative in relatives {
            match Marker::parse(&relative) {
                Some(marker) => by_invocation
                    .entry(marker.invocation_id.clone())
                    .or_default()
                    .push((marker, relative)),
                None => {
                    follow.seen.insert(relative);
                }
            }
        }
        let mut applied = 0usize;
        for (invocation_id, mut markers) in by_invocation {
            markers.sort_by_key(|(marker, _)| marker.first.unwrap_or(i64::MAX));
            for (marker, relative) in markers {
                if marker.writer != self.writer {
                    match marker.first {
                        None => {
                            self.archived(&invocation_id).await;
                        }
                        Some(first) => applied += self.replay(&marker, first).await?,
                    }
                }
                if follow.newest.as_deref() < Some(relative.as_str()) {
                    follow.newest = Some(relative.clone());
                }
                follow.seen.insert(relative);
            }
        }
        if let Some(newest) = follow.newest.clone() {
            let floor = format!("{:013}", marker_millis(&newest).saturating_sub(window));
            follow.seen = follow.seen.split_off(&floor);
            if let Err(e) = fs::write(self.position_path(), &newest).await {
                warn!("Failed to save the journal position: {}", e);
            }
        }
        Ok(applied)
    }

    /// Applies the segment of one marker; one that starts past what this
    /// replica applied first gets the segments before it.
    async fn replay(&self, marker: &Marker, first: i64) -> anyhow::Result<usize> {
        let invocation_id = &marker.invocation_id;
        let cursor = self.cursor(invocation_id).await;
        let mut cursor = cursor.lock().await;
        cursor.touched = Instant::now();
        if cursor.applied == i64::MAX {
            return Ok(0);
        }
        if first > cursor.applied {
            return self.fill_locked(invocation_id, &mut cursor).await;
        }
        let from = cursor.applied;
        let key = ObjectPath::from(format!("{}{}", self.segments, marker.segment(first)));
        let body = self.store.get(&key).await?.bytes().await?;
        for entry in decode_entries(body) {
            if !self.apply_entry(invocation_id, &mut cursor, entry).await {
                debug!(
                    "BES journal: {} has a gap at {}",
                    invocation_id, cursor.applied
                );
                break;
            }
        }
        self.save_cursor(invocation_id, &cursor).await;
        Ok((cursor.applied - from) as usize)
    }

    /// Takes in an archived build this replica did not finish from the
    /// journal, and says whether it is on disk now, never will be, or the
    /// attempt failed.
    async fn archived(&self, invocation_id: &str) -> Intake {
        if self.storage.is_finished_on_disk(invocation_id) {
            return Intake::Taken;
        }
        let started = Instant::now();
        debug!("BES journal: taking in archived {}", invocation_id);
        let cursor = self.cursor(invocation_id).await;
        let mut cursor = cursor.lock().await;
        debug!(
            "BES journal: archived {}: cursor held after {:?}",
            invocation_id,
            started.elapsed()
        );
        if self.storage.is_finished_on_disk(invocation_id) {
            return Intake::Taken;
        }
        let dated = self
            .archive
            .uploaded_before(invocation_id, self.storage.retention_cutoff())
            .await;
        debug!(
            "BES journal: archived {}: dated after {:?}",
            invocation_id,
            started.elapsed()
        );
        match dated {
            Ok(true) => return Intake::Never,
            Ok(false) => {}
            Err(e) => warn!("BES journal: dating {} failed: {}", invocation_id, e),
        }
        let fetched = self.archive.fetch(invocation_id).await;
        debug!(
            "BES journal: archived {}: fetched ({:?}) after {:?}",
            invocation_id,
            fetched.as_ref().ok(),
            started.elapsed()
        );
        match fetched {
            Ok(true) if self.storage.is_past_retention(invocation_id).await => {
                let _ = self.storage.discard_partial(invocation_id).await;
                Intake::Never
            }
            Ok(true) => match self.storage.import_invocation(invocation_id).await {
                Ok(()) => {
                    cursor.applied = i64::MAX;
                    cursor.durable = i64::MAX;
                    info!(
                        "BES journal: {} taken from the archive in {:?}",
                        invocation_id,
                        started.elapsed()
                    );
                    Intake::Taken
                }
                Err(e) => {
                    warn!("BES journal: importing {} failed: {}", invocation_id, e);
                    Intake::Failed
                }
            },
            Ok(false) => Intake::Never,
            Err(e) => {
                warn!("BES journal: fetching {} failed: {}", invocation_id, e);
                Intake::Failed
            }
        }
    }

    /// Imports every archived build this replica does not have finished on
    /// disk, but those in `sync.skipped`. A replica whose disk started empty
    /// before the leader had archived its history gets it this way, and so
    /// does one that replayed a build with a gap and then failed to take its
    /// archive in when the build was archived. A failed import is retried in
    /// the next rounds, up to [`IMPORT_ATTEMPTS`].
    pub async fn sync_archive(&self, sync: &mut ArchiveSync) -> anyhow::Result<usize> {
        let started = Instant::now();
        let mut imported = 0usize;
        for invocation_id in self.archive.archived().await? {
            if sync.skipped.contains(&invocation_id)
                || self.storage.is_finished_on_disk(&invocation_id)
            {
                continue;
            }
            match self.archived(&invocation_id).await {
                Intake::Taken => {
                    sync.failures.remove(&invocation_id);
                    imported += 1;
                }
                Intake::Never => {
                    sync.failures.remove(&invocation_id);
                    sync.skipped.insert(invocation_id);
                }
                Intake::Failed => {
                    let failures = sync.failures.entry(invocation_id.clone()).or_default();
                    *failures += 1;
                    if *failures >= IMPORT_ATTEMPTS {
                        warn!(
                            "BES journal: giving up on {} after {} failed imports",
                            invocation_id, failures
                        );
                        sync.failures.remove(&invocation_id);
                        sync.skipped.insert(invocation_id);
                    }
                }
            }
        }
        if imported > 0 {
            info!(
                "BES journal: {} archived builds imported in {:?}",
                imported,
                started.elapsed()
            );
        }
        Ok(imported)
    }

    /// Follows the log every `interval` until the process exits, and drops
    /// idle cursors.
    pub fn spawn_follower(self: Arc<Self>, interval: Duration) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let started = Instant::now();
                match self.catch_up().await {
                    Ok(0) => {}
                    Ok(n) => debug!(
                        "BES journal: applied {} events in {:?}",
                        n,
                        started.elapsed()
                    ),
                    Err(e) => warn!("BES journal: follow round failed: {}", e),
                }
                self.cursors.retain(|_, cursor| match cursor.try_lock() {
                    Ok(cursor) => cursor.touched.elapsed() < CURSOR_IDLE,
                    Err(_) => true,
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BesConfig;
    use object_store::memory::InMemory;
    use rbe_proto::google::devtools::build::v1::StreamId;

    const ID: &str = "7f0c9e8a-2b1d-4c3e-8f5a-1d2c3b4a5e6f";

    fn event(seq: i64) -> OrderedBuildEvent {
        OrderedBuildEvent {
            stream_id: Some(StreamId {
                invocation_id: ID.into(),
                ..Default::default()
            }),
            sequence_number: seq,
            event: None,
        }
    }

    fn entry(seq: i64) -> Entry {
        Entry::Event(Box::new(PublishBuildToolEventStreamRequest {
            ordered_build_event: Some(event(seq)),
            ..Default::default()
        }))
    }

    fn body(seqs: std::ops::RangeInclusive<i64>) -> Bytes {
        let mut out = BytesMut::new();
        for seq in seqs {
            encode_entry(&entry(seq), &mut out);
        }
        out.freeze()
    }

    async fn replica(store: &Arc<dyn ObjectStore>, dir: &std::path::Path, name: &str) -> Journal {
        let config = BesConfig {
            data_dir: dir.to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        };
        let storage = BesStorage::new(config.clone()).await.unwrap();
        let archive = Arc::new(Archive::new(store.clone(), "p/", config));
        Journal::new(store.clone(), "p/", name, storage, archive)
    }

    /// Writes events `seqs` as the leader would: offered, then journaled.
    async fn lead(journal: &Journal, seqs: std::ops::RangeInclusive<i64>) {
        for seq in seqs.clone() {
            assert_eq!(journal.offer(ID, &event(seq)).await, Offer::Journal);
        }
        journal
            .write(ID, *seqs.start(), *seqs.end(), body(seqs))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    async fn applied(journal: &Journal) -> i64 {
        journal.cursor(ID).await.lock().await.applied
    }

    #[test]
    fn entries_round_trip() {
        let mut out = BytesMut::new();
        encode_entry(&Entry::Annex(LeaderAnnex::default()), &mut out);
        encode_entry(&entry(3), &mut out);
        assert_eq!(
            decode_entries(out.freeze()),
            vec![Entry::Annex(LeaderAnnex::default()), entry(3)]
        );
    }

    #[test]
    fn markers_parse_back() {
        let marker = Marker::parse("1760300000000-rbe_cache_0.0000002a/inv_1/0000000042").unwrap();
        assert_eq!(marker.millis, 1_760_300_000_000);
        assert_eq!(marker.writer, "rbe_cache_0.0000002a");
        assert_eq!(marker.invocation_id, "inv_1");
        assert_eq!(marker.first, Some(42));
        assert_eq!(
            marker.segment(42),
            "inv_1/0000000042-1760300000000-rbe_cache_0.0000002a"
        );
        assert_eq!(
            Marker::parse("1760300000000-w/inv/archived").unwrap().first,
            None
        );
        assert_eq!(segment_first("0000000042-1760300000000-w"), Some(42));
    }

    #[tokio::test]
    async fn a_live_event_is_applied_once_and_acknowledged_once_durable() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dir = tempfile::tempdir().unwrap();
        let journal = replica(&store, dir.path(), "a").await;
        assert_eq!(journal.offer(ID, &event(2)).await, Offer::Gap);
        assert_eq!(journal.offer(ID, &event(1)).await, Offer::Journal);
        assert_eq!(journal.offer(ID, &event(1)).await, Offer::Journal);
        journal.write(ID, 1, 1, body(1..=1)).await.unwrap();
        assert_eq!(journal.offer(ID, &event(1)).await, Offer::Durable);
        assert_eq!(journal.offer(ID, &event(2)).await, Offer::Journal);
    }

    #[tokio::test]
    async fn a_follower_applies_what_the_leader_journaled() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let leader = replica(&store, a.path(), "a").await;
        let follower = replica(&store, b.path(), "b").await;
        follower.resume(true).await;
        lead(&leader, 1..=2).await;
        assert_eq!(follower.catch_up().await.unwrap(), 2);
        assert_eq!(
            leader.catch_up().await.unwrap(),
            0,
            "its own segments are skipped"
        );
        assert_eq!(follower.offer(ID, &event(2)).await, Offer::Durable);
        assert_eq!(follower.offer(ID, &event(3)).await, Offer::Journal);
    }

    #[tokio::test]
    async fn a_follower_that_missed_segments_reads_them_back() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let leader = replica(&store, a.path(), "a").await;
        lead(&leader, 1..=2).await;
        let follower = replica(&store, b.path(), "b").await;
        follower.resume(false).await;
        lead(&leader, 3..=4).await;
        assert_eq!(follower.catch_up().await.unwrap(), 4);
        assert_eq!(applied(&follower).await, 5);
    }

    #[tokio::test]
    async fn a_new_leader_fills_a_gap_from_the_segments() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let old = replica(&store, a.path(), "a").await;
        lead(&old, 1..=3).await;
        let new = replica(&store, b.path(), "b").await;
        assert_eq!(new.offer(ID, &event(4)).await, Offer::Gap);
        assert_eq!(new.fill(ID).await.unwrap(), 3);
        assert_eq!(new.offer(ID, &event(3)).await, Offer::Durable);
        assert_eq!(new.offer(ID, &event(4)).await, Offer::Journal);
    }

    #[tokio::test]
    async fn a_standby_imports_the_archived_builds_it_lacks_within_retention() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let leader = tempfile::tempdir().unwrap();
        let config = |dir: &std::path::Path| BesConfig {
            data_dir: dir.to_path_buf(),
            max_retention_days: Some(30),
            ..Default::default()
        };
        const OLD: &str = "0d1e2f3a-4b5c-4d6e-8f70-8192a3b4c5d6";
        for (id, days_ago) in [(ID, 1), (OLD, 40)] {
            let dir = leader.path().join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let summary = crate::models::BuildSummary {
                invocation_id: id.to_string(),
                end_time: Some(
                    (chrono::Utc::now() - chrono::Duration::days(days_ago)).to_rfc3339(),
                ),
                ..Default::default()
            };
            std::fs::write(
                dir.join("summary.json"),
                serde_json::to_string(&summary).unwrap(),
            )
            .unwrap();
            Archive::new(store.clone(), "p/", config(leader.path()))
                .upload(id)
                .await
                .unwrap();
        }

        let standby = tempfile::tempdir().unwrap();
        let storage = BesStorage::new(config(standby.path())).await.unwrap();
        let archive = Arc::new(Archive::new(store.clone(), "p/", config(standby.path())));
        let journal = Journal::new(store.clone(), "p/", "b", storage.clone(), archive);
        let mut sync = ArchiveSync::default();
        assert_eq!(journal.sync_archive(&mut sync).await.unwrap(), 1);
        assert!(storage.is_finished_on_disk(ID));
        assert!(!standby.path().join(OLD).exists());
        assert_eq!(sync.skipped, HashSet::from([OLD.to_string()]));
        assert_eq!(journal.sync_archive(&mut sync).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_standby_replaces_a_partial_copy_of_an_archived_build() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let leader = tempfile::tempdir().unwrap();
        let config = |dir: &std::path::Path| BesConfig {
            data_dir: dir.to_path_buf(),
            ..Default::default()
        };
        let dir = leader.path().join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        let summary = crate::models::BuildSummary {
            invocation_id: ID.to_string(),
            end_time: Some(chrono::Utc::now().to_rfc3339()),
            ..Default::default()
        };
        std::fs::write(
            dir.join("summary.json"),
            serde_json::to_string(&summary).unwrap(),
        )
        .unwrap();
        Archive::new(store.clone(), "p/", config(leader.path()))
            .upload(ID)
            .await
            .unwrap();

        let standby = tempfile::tempdir().unwrap();
        let partial = standby.path().join(ID);
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("events.jsonl"), b"{}\n").unwrap();
        let storage = BesStorage::new(config(standby.path())).await.unwrap();
        let archive = Arc::new(Archive::new(store.clone(), "p/", config(standby.path())));
        let journal = Journal::new(store.clone(), "p/", "b", storage.clone(), archive);
        assert!(!storage.is_finished_on_disk(ID));

        let mut sync = ArchiveSync::default();
        assert_eq!(journal.sync_archive(&mut sync).await.unwrap(), 1);
        assert!(storage.is_finished_on_disk(ID));
        assert!(sync.skipped.is_empty());
    }

    #[tokio::test]
    async fn a_standby_skips_archived_builds_uploaded_before_its_floor_without_fetching() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let leader = tempfile::tempdir().unwrap();
        let config = |dir: &std::path::Path| BesConfig {
            data_dir: dir.to_path_buf(),
            ..Default::default()
        };
        let dir = leader.path().join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        let summary = crate::models::BuildSummary {
            invocation_id: ID.to_string(),
            end_time: Some("2099-01-01T00:00:00Z".to_string()),
            ..Default::default()
        };
        std::fs::write(
            dir.join("summary.json"),
            serde_json::to_string(&summary).unwrap(),
        )
        .unwrap();
        Archive::new(store.clone(), "p/", config(leader.path()))
            .upload(ID)
            .await
            .unwrap();

        let standby = tempfile::tempdir().unwrap();
        let floor = chrono::Utc::now() + chrono::Duration::minutes(1);
        std::fs::write(standby.path().join(".retention-floor"), floor.to_rfc3339()).unwrap();
        let storage = BesStorage::new(config(standby.path())).await.unwrap();
        let archive = Arc::new(Archive::new(store.clone(), "p/", config(standby.path())));
        let journal = Journal::new(store.clone(), "p/", "b", storage.clone(), archive);
        let mut sync = ArchiveSync::default();
        assert_eq!(journal.sync_archive(&mut sync).await.unwrap(), 0);
        assert!(
            !standby.path().join(ID).exists(),
            "its summary ends after the floor, so only the upload time keeps it out"
        );
        assert_eq!(sync.skipped, HashSet::from([ID.to_string()]));
    }

    #[tokio::test]
    async fn a_restarted_replica_rebuilds_a_running_build_from_its_first_event() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dir = tempfile::tempdir().unwrap();
        let before = replica(&store, dir.path(), "a").await;
        lead(&before, 1..=3).await;
        std::fs::create_dir_all(dir.path().join(ID)).unwrap();
        std::fs::write(dir.path().join(ID).join("events.jsonl"), "{}\n").unwrap();
        std::fs::write(dir.path().join(ID).join(SEQ_FILE), "4").unwrap();
        drop(before);

        let after = replica(&store, dir.path(), "a").await;
        assert_eq!(after.offer(ID, &event(4)).await, Offer::Gap);
        assert!(
            !dir.path().join(ID).join("events.jsonl").exists(),
            "the partial build is discarded"
        );
        assert_eq!(after.fill(ID).await.unwrap(), 3);
        assert_eq!(after.offer(ID, &event(2)).await, Offer::Durable);
        assert_eq!(after.offer(ID, &event(4)).await, Offer::Journal);
    }

    #[tokio::test]
    async fn a_follower_takes_in_an_archived_build_whose_journal_has_a_gap() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let leader = replica(&store, a.path(), "a").await;
        lead(&leader, 1..=3).await;
        leader.write(ID, 5, 6, body(5..=6)).await.unwrap();
        let summary = crate::models::BuildSummary {
            invocation_id: ID.to_string(),
            end_time: Some(chrono::Utc::now().to_rfc3339()),
            ..Default::default()
        };
        std::fs::create_dir_all(a.path().join(ID)).unwrap();
        std::fs::write(
            a.path().join(ID).join("summary.json"),
            serde_json::to_string(&summary).unwrap(),
        )
        .unwrap();
        let config = BesConfig {
            data_dir: a.path().to_path_buf(),
            max_retention_days: None,
            ..Default::default()
        };
        let records = |n: usize, package: &str, labels: usize| -> String {
            (0..n)
                .map(|i| {
                    serde_json::json!({
                        "label": format!("//{package}:t{}", i % labels),
                        "target_kind": "genrule",
                        "invocation_id": ID,
                        "status": "success",
                        "tags": [],
                        "build_start_time": null,
                        "build_end_time": null,
                    })
                    .to_string()
                        + "\n"
                })
                .collect()
        };
        std::fs::write(
            a.path().join(ID).join("targets.jsonl"),
            records(50, "pkg", 50),
        )
        .unwrap();
        std::fs::write(a.path().join(ID).join("tests.jsonl"), "").unwrap();
        Archive::new(store.clone(), "p/", config)
            .upload(ID)
            .await
            .unwrap();
        leader.write_archived(ID).await.unwrap();

        std::fs::create_dir_all(b.path().join(ID)).unwrap();
        std::fs::write(b.path().join(ID).join("events.jsonl"), "{}\n").unwrap();
        std::fs::write(b.path().join(ID).join(SEQ_FILE), "4").unwrap();
        std::fs::write(b.path().join("targets.jsonl"), records(2_000, "old", 100)).unwrap();
        let follower = replica(&store, b.path(), "b").await;
        follower.resume(false).await;
        let storage = follower.storage.clone();
        let warm_up = tokio::spawn(async move { storage.warm_up().await });
        tokio::time::timeout(Duration::from_secs(20), follower.catch_up())
            .await
            .expect("catch_up hangs on an archived build with a gap")
            .unwrap();
        warm_up.await.unwrap().unwrap();
        let history = std::fs::read_to_string(b.path().join("targets.jsonl")).unwrap();
        assert_eq!(
            history.lines().count(),
            2_050,
            "the archived executions are imported"
        );
        assert_eq!(applied(&follower).await, i64::MAX);
    }

    #[tokio::test]
    async fn a_follower_reads_the_segments_before_a_gap_once() {
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let leader = replica(&inner, a.path(), "a").await;
        for seq in 1..=150 {
            lead(&leader, seq..=seq).await;
        }
        for seq in 152..=300 {
            leader.write(ID, seq, seq, body(seq..=seq)).await.unwrap();
        }
        let throttle = object_store::throttle::ThrottleConfig {
            wait_get_per_call: Duration::from_millis(2),
            ..Default::default()
        };
        let slow: Arc<dyn ObjectStore> = Arc::new(object_store::throttle::ThrottledStore::new(
            inner.clone(),
            throttle,
        ));
        let follower = replica(&slow, b.path(), "b").await;
        follower.resume(false).await;
        let replayed = tokio::time::timeout(Duration::from_secs(15), follower.catch_up())
            .await
            .expect("every marker past the gap reads the segments before it again")
            .unwrap();
        assert_eq!(replayed, 150);
        assert_eq!(applied(&follower).await, 151);
    }

    /// Polls `journal` until it applied every event before `next`.
    async fn wait_applied(journal: &Journal, next: i64) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while applied(journal).await != next {
            assert!(Instant::now() < deadline, "never reached {next}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_spawned_follower_keeps_up_with_the_leader() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let leader = replica(&store, a.path(), "a").await;
        let follower = Arc::new(replica(&store, b.path(), "b").await);
        follower.resume(true).await;
        follower.clone().spawn_follower(Duration::from_millis(5));

        lead(&leader, 1..=2).await;
        wait_applied(&follower, 3).await;
        lead(&leader, 3..=4).await;
        wait_applied(&follower, 5).await;
    }

    #[tokio::test]
    async fn a_spawned_follower_retries_after_a_failed_round() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let leader = replica(&store, a.path(), "a").await;
        lead(&leader, 1..=2).await;
        let segments: Vec<_> = store
            .list(Some(&ObjectPath::from("p/bes/segments")))
            .map_ok(|meta| meta.location)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(segments.len(), 1);
        let segment = store
            .get(&segments[0])
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        store.delete(&segments[0]).await.unwrap();
        let follower = Arc::new(replica(&store, b.path(), "b").await);
        follower.resume(false).await;
        assert!(follower.catch_up().await.is_err());

        follower.clone().spawn_follower(Duration::from_millis(5));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(applied(&follower).await, 1);
        store
            .put(&segments[0], PutPayload::from_bytes(segment))
            .await
            .unwrap();
        wait_applied(&follower, 3).await;
    }

    #[tokio::test]
    async fn a_spawned_follower_drops_only_idle_cursors() {
        let Some(long_ago) = Instant::now().checked_sub(CURSOR_IDLE + Duration::from_secs(1))
        else {
            return;
        };
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dir = tempfile::tempdir().unwrap();
        let follower = Arc::new(replica(&store, dir.path(), "a").await);
        let idle = follower.cursor(ID).await;
        idle.lock().await.touched = long_ago;
        follower.cursor("recent").await;
        let busy = follower.cursor("busy").await;
        let mut held = busy.lock().await;
        held.touched = long_ago;
        follower.clone().spawn_follower(Duration::from_millis(5));

        let deadline = Instant::now() + Duration::from_secs(30);
        while follower.cursors.contains_key(ID) {
            assert!(Instant::now() < deadline, "the idle cursor stays");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(follower.cursors.contains_key("recent"));
        assert!(follower.cursors.contains_key("busy"), "a held cursor stays");
    }
}
