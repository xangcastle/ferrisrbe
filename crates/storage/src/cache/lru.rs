//! Least-recently-used bookkeeping shared by the disk CAS, the disk Action
//! Cache and the in-memory L1 Action Cache.
//!
//! Recency is a monotonic counter: `order` maps counter to digest and
//! `positions` maps digest to counter, so a touch is an `O(log n)` re-insert
//! at the most recently used end and the eviction victim is always the
//! smallest counter. Counters never repeat, so a digest occupies exactly one
//! slot however often it is touched.
//!
//! The tracked sizes are also the byte accounting of the stores that use it:
//! bytes are added when content starts being tracked and subtracted when it
//! stops, so the total can neither count a file twice nor go below zero.

use std::collections::{BTreeMap, HashMap, HashSet};

use rbe_core::types::DigestInfo;

/// Recency order and recorded size of every tracked digest.
pub struct LruState {
    /// Counter to digest; the smallest counter is the least recently used.
    order: BTreeMap<u64, DigestInfo>,
    positions: HashMap<DigestInfo, u64>,
    sizes: HashMap<DigestInfo, u64>,
    /// Content hash to the digest key currently tracking it.
    ///
    /// A digest read back from the on-disk layout carries the hash but not
    /// the size the entry was written under (for the Action Cache that size
    /// is the declared size of the Action proto, unrelated to the file). The
    /// same entry can therefore be known under two keys; indexing presence
    /// by hash lets [`LruState::insert_at`] recognise it and never count one
    /// entry twice.
    hash_index: HashMap<[u8; 32], DigestInfo>,
    next_counter: u64,
    bytes: u64,
    /// Entries of at least this size are large; `0` tracks no size class.
    large_threshold: u64,
    large_bytes: u64,
    /// The large entries of `order`, so evicting among them alone skips no
    /// small ones.
    large_order: BTreeMap<u64, DigestInfo>,
    /// Hashes removed while a disk scan is being folded in: the scan's
    /// snapshot may still list them, and they must not come back.
    removed_during_restore: Option<HashSet<[u8; 32]>>,
}

impl LruState {
    pub fn new() -> Self {
        Self {
            order: BTreeMap::new(),
            positions: HashMap::new(),
            sizes: HashMap::new(),
            hash_index: HashMap::new(),
            next_counter: 1,
            bytes: 0,
            large_threshold: 0,
            large_bytes: 0,
            large_order: BTreeMap::new(),
            removed_during_restore: None,
        }
    }

    /// Counts entries of at least `threshold` bytes as large, so
    /// [`Self::large_bytes`] and [`Self::evict_large`] can bound them on
    /// their own; `0` tracks no size class. Entries already tracked are
    /// reclassified.
    pub fn set_large_threshold(&mut self, threshold: u64) {
        self.large_threshold = threshold;
        self.large_bytes = 0;
        self.large_order.clear();
        for (&counter, digest) in &self.order {
            let size = self.sizes.get(digest).copied().unwrap_or(0);
            if self.is_large(size) {
                self.large_bytes += size;
                self.large_order.insert(counter, *digest);
            }
        }
    }

    fn is_large(&self, size: u64) -> bool {
        self.large_threshold > 0 && size >= self.large_threshold
    }

    /// Recorded size of the large entries.
    pub fn large_bytes(&self) -> u64 {
        self.large_bytes
    }

    /// Removes large entries, least recently used first, until their
    /// recorded sizes add up to at least `free_bytes` or none is left,
    /// leaving every small entry in place. Returns them in eviction order.
    pub fn evict_large(&mut self, mut free_bytes: u64) -> Vec<(DigestInfo, u64)> {
        let mut removed = Vec::new();
        while free_bytes > 0 {
            let Some((counter, digest)) = self.large_order.pop_first() else {
                break;
            };
            self.order.remove(&counter);
            self.positions.remove(&digest);
            if let Some(removed) = &mut self.removed_during_restore {
                removed.insert(digest.hash);
            }
            let size = self.forget(&digest).unwrap_or(0);
            removed.push((digest, size));
            free_bytes = free_bytes.saturating_sub(size);
        }
        removed
    }

    /// Starts folding in a disk scan: from now on, content removed is
    /// remembered so [`Self::insert_at`] does not restore it from the scan's
    /// snapshot.
    pub fn begin_restore(&mut self) {
        self.removed_during_restore = Some(HashSet::new());
    }

    pub fn end_restore(&mut self) {
        self.removed_during_restore = None;
    }

    /// Recorded size of every tracked entry, i.e. the bytes on disk.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// An empty state whose touches all rank above `stamp`: a store opened at
    /// `stamp` serves before its scan restores the older entries from their
    /// mtimes, and what it touches meanwhile is more recent than any of them.
    pub fn ranked_above(stamp: u64) -> Self {
        let mut lru = Self::new();
        lru.floor_counter(stamp);
        lru
    }

    /// Guarantees that every counter handed out from now on sorts after
    /// `stamp`, so live touches rank above entries restored from mtimes.
    pub fn floor_counter(&mut self, stamp: u64) {
        self.next_counter = self.next_counter.max(stamp + 1);
    }

    /// Marks `digest` most recently used and records `size` for it.
    ///
    /// Content already tracked under another key (a scanned entry carries
    /// the file size, a live one the declared size) moves to this key, so
    /// one file never holds two slots.
    pub fn touch(&mut self, digest: DigestInfo, size: u64) {
        if let Some(old_counter) = self.positions.remove(&digest) {
            self.unrank(old_counter);
            self.forget(&digest);
        } else if let Some(&other) = self.hash_index.get(&digest.hash) {
            if let Some(old_counter) = self.positions.remove(&other) {
                self.unrank(old_counter);
            }
            self.forget(&other);
        }
        let counter = self.next_counter;
        self.next_counter += 1;
        self.track(digest, size, counter);
    }

    pub fn contains(&self, digest: &DigestInfo) -> bool {
        self.positions.contains_key(digest)
    }

    /// Tracks `digest` at the recency rank of `stamp` (an mtime in
    /// milliseconds) rather than at the most recently used end, restoring the
    /// order of entries found on disk without touching each one.
    ///
    /// Returns `false` without changes when the content hash is already
    /// tracked under any key, i.e. a live write accounted for it first.
    pub fn insert_at(&mut self, digest: DigestInfo, size: u64, stamp: u64) -> bool {
        let removed = self
            .removed_during_restore
            .as_ref()
            .is_some_and(|removed| removed.contains(&digest.hash));
        if removed || self.hash_index.contains_key(&digest.hash) {
            return false;
        }
        let mut counter = stamp.max(1);
        while self.order.contains_key(&counter) {
            counter += 1;
        }
        self.track(digest, size, counter);
        self.next_counter = self.next_counter.max(counter + 1);
        true
    }

    /// Stops tracking `digest`, whose content is gone from disk; returns
    /// its recorded size. Called for a digest a running scan has not folded
    /// in yet, it keeps the scan from restoring it.
    pub fn remove(&mut self, digest: DigestInfo) -> Option<u64> {
        if let Some(removed) = &mut self.removed_during_restore {
            removed.insert(digest.hash);
        }
        let counter = self.positions.remove(&digest)?;
        self.unrank(counter);
        self.forget(&digest)
    }

    /// Removes and returns the least recently used digest and its size.
    pub fn pop_lru(&mut self) -> Option<(DigestInfo, u64)> {
        let (counter, digest) = self.order.pop_first()?;
        self.large_order.remove(&counter);
        self.positions.remove(&digest);
        if let Some(removed) = &mut self.removed_during_restore {
            removed.insert(digest.hash);
        }
        let size = self.forget(&digest).unwrap_or(0);
        Some((digest, size))
    }

    /// Removes digests, least recently used first, until their recorded
    /// sizes add up to at least `free_bytes` or nothing is left. Returns the
    /// removed digests with their sizes, in eviction order.
    pub fn evict(&mut self, mut free_bytes: u64) -> Vec<(DigestInfo, u64)> {
        let mut removed = Vec::new();
        while free_bytes > 0 {
            let Some((digest, size)) = self.pop_lru() else {
                break;
            };
            removed.push((digest, size));
            free_bytes = free_bytes.saturating_sub(size);
        }
        removed
    }

    /// Every tracked digest, in no particular order.
    pub fn digests(&self) -> Vec<DigestInfo> {
        self.sizes.keys().copied().collect()
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn track(&mut self, digest: DigestInfo, size: u64, counter: u64) {
        self.order.insert(counter, digest);
        if self.is_large(size) {
            self.large_order.insert(counter, digest);
            self.large_bytes += size;
        }
        self.positions.insert(digest, counter);
        self.bytes += size;
        if let Some(previous) = self.sizes.insert(digest, size) {
            self.bytes -= previous;
            if self.is_large(previous) {
                self.large_bytes -= previous;
            }
        }
        self.hash_index.insert(digest.hash, digest);
    }

    /// Takes `counter` out of the recency orders.
    fn unrank(&mut self, counter: u64) {
        self.order.remove(&counter);
        self.large_order.remove(&counter);
    }

    /// Drops the size and hash-index records of a digest already removed
    /// from the recency order. The hash index keeps pointing at another key
    /// for the same content, if that key is the one it currently tracks.
    fn forget(&mut self, digest: &DigestInfo) -> Option<u64> {
        if self.hash_index.get(&digest.hash) == Some(digest) {
            self.hash_index.remove(&digest.hash);
        }
        let size = self.sizes.remove(digest)?;
        self.bytes -= size;
        if self.is_large(size) {
            self.large_bytes -= size;
        }
        Some(size)
    }
}

impl Default for LruState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(seed: u8) -> DigestInfo {
        DigestInfo::new(&format!("{:064x}", seed), 8).unwrap()
    }

    #[test]
    fn insert_at_ranks_by_stamp_below_live_touches() {
        let mut lru = LruState::new();
        let live = digest(1);
        let old = digest(2);
        let older = digest(3);
        lru.floor_counter(1_000);
        lru.touch(live, 5);
        assert!(lru.insert_at(old, 6, 500));
        assert!(lru.insert_at(older, 7, 500));
        assert!(lru.contains(&old));
        assert_eq!(lru.pop_lru(), Some((old, 6)));
        assert_eq!(lru.pop_lru(), Some((older, 7)));
        assert_eq!(lru.pop_lru(), Some((live, 5)));
    }

    #[test]
    fn insert_at_skips_a_hash_already_tracked_under_a_different_size() {
        let mut lru = LruState::new();
        let hash = digest(1).hash;
        let live = DigestInfo { hash, size: 42 };
        let scanned = DigestInfo { hash, size: 0 };
        lru.touch(live, 5);
        assert!(!lru.insert_at(scanned, 5, 1));
        assert!(!lru.contains(&scanned));
        assert_eq!(lru.pop_lru(), Some((live, 5)));
    }

    #[test]
    fn pop_lru_returns_oldest_touched_entry() {
        let mut lru = LruState::new();
        let a = digest(1);
        let b = digest(2);
        let c = digest(3);
        lru.touch(a, 10);
        lru.touch(b, 20);
        lru.touch(c, 30);

        assert_eq!(lru.pop_lru(), Some((a, 10)));
        assert_eq!(lru.pop_lru(), Some((b, 20)));
        assert_eq!(lru.pop_lru(), Some((c, 30)));
        assert!(lru.pop_lru().is_none());
    }

    #[test]
    fn touch_moves_entry_to_mru_and_updates_size() {
        let mut lru = LruState::new();
        let a = digest(1);
        let b = digest(2);
        lru.touch(a, 10);
        lru.touch(b, 20);
        lru.touch(a, 11);

        assert_eq!(lru.len(), 2);
        assert_eq!(lru.pop_lru(), Some((b, 20)));
        assert_eq!(lru.pop_lru(), Some((a, 11)));
    }

    #[test]
    fn remove_returns_recorded_size() {
        let mut lru = LruState::new();
        let a = digest(1);
        lru.touch(a, 42);

        assert_eq!(lru.remove(a), Some(42));
        assert_eq!(lru.remove(a), None);
        assert!(lru.is_empty());
    }

    #[test]
    fn evict_frees_bytes_oldest_first() {
        let mut lru = LruState::new();
        let a = digest(1);
        let b = digest(2);
        let c = digest(3);
        lru.touch(a, 10);
        lru.touch(b, 20);
        lru.touch(c, 30);

        assert_eq!(lru.evict(30), vec![(a, 10), (b, 20)]);
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.pop_lru(), Some((c, 30)));
    }

    #[test]
    fn evicted_hash_can_be_reinserted_from_a_scan() {
        let mut lru = LruState::new();
        let a = digest(1);
        lru.touch(a, 10);
        assert_eq!(lru.evict(10), vec![(a, 10)]);
        assert!(lru.insert_at(
            DigestInfo {
                hash: a.hash,
                size: 0
            },
            10,
            1
        ));
    }

    #[test]
    fn content_removed_while_a_scan_is_folded_in_is_not_restored() {
        let mut lru = LruState::new();
        lru.begin_restore();
        lru.remove(digest(1));
        assert!(!lru.insert_at(digest(1), 8, 10));
        assert!(lru.insert_at(digest(2), 8, 11));
        lru.end_restore();
        assert_eq!((lru.len(), lru.bytes()), (1, 8));
        assert!(
            lru.insert_at(digest(1), 8, 12),
            "a later scan may find it again"
        );
    }

    #[test]
    fn a_touch_under_another_size_takes_over_the_scanned_slot() {
        let mut lru = LruState::new();
        let scanned = DigestInfo {
            size: 0,
            ..digest(3)
        };
        assert!(lru.insert_at(scanned, 100, 5));
        lru.touch(digest(3), 100);
        assert_eq!((lru.len(), lru.bytes()), (1, 100));
        assert_eq!(lru.pop_lru(), Some((digest(3), 100)));
        assert_eq!(lru.bytes(), 0);
    }

    #[test]
    fn bytes_follow_what_is_tracked() {
        let mut lru = LruState::new();
        lru.touch(digest(1), 10);
        lru.touch(digest(1), 30);
        lru.touch(digest(2), 5);
        assert_eq!(lru.bytes(), 35);
        assert_eq!(lru.remove(digest(1)), Some(30));
        assert_eq!(lru.remove(digest(1)), None);
        assert_eq!(lru.bytes(), 5);
    }

    #[test]
    fn large_entries_are_evicted_among_themselves_and_counted_apart() {
        let mut lru = LruState::new();
        lru.set_large_threshold(100);
        let (small_a, big_a, small_b, big_b) = (digest(1), digest(2), digest(3), digest(4));
        lru.touch(small_a, 10);
        lru.touch(big_a, 100);
        lru.touch(small_b, 20);
        lru.touch(big_b, 300);
        assert_eq!((lru.bytes(), lru.large_bytes()), (430, 400));

        assert_eq!(lru.evict_large(150), vec![(big_a, 100), (big_b, 300)]);
        assert_eq!((lru.bytes(), lru.large_bytes()), (30, 0));
        assert_eq!(lru.pop_lru(), Some((small_a, 10)));
        assert_eq!(lru.pop_lru(), Some((small_b, 20)));
        assert!(lru.evict_large(1).is_empty());
    }

    #[test]
    fn a_touch_across_the_size_threshold_moves_the_bytes_between_classes() {
        let mut lru = LruState::new();
        lru.set_large_threshold(100);
        lru.touch(digest(1), 50);
        lru.touch(digest(1), 150);
        assert_eq!((lru.bytes(), lru.large_bytes()), (150, 150));
        lru.touch(digest(1), 50);
        assert_eq!((lru.bytes(), lru.large_bytes()), (50, 0));
        assert_eq!(lru.remove(digest(1)), Some(50));
        assert_eq!((lru.bytes(), lru.large_bytes()), (0, 0));
    }

    #[test]
    fn the_threshold_reclassifies_what_is_already_tracked() {
        let mut lru = LruState::new();
        lru.touch(digest(1), 50);
        assert!(lru.insert_at(digest(2), 500, 1));
        assert_eq!(lru.large_bytes(), 0);
        lru.set_large_threshold(100);
        assert_eq!(lru.large_bytes(), 500);
        assert_eq!(lru.evict_large(1), vec![(digest(2), 500)]);
        assert_eq!((lru.len(), lru.bytes()), (1, 50));
    }

    #[test]
    fn floor_counter_seeds_recency_above_stamp() {
        let mut lru = LruState::new();
        let a = digest(1);
        let b = digest(2);
        lru.touch(a, 10);
        lru.floor_counter(1_000);
        lru.touch(b, 20);

        assert_eq!(lru.pop_lru(), Some((a, 10)));
        assert_eq!(lru.pop_lru(), Some((b, 20)));
    }
}
