//! Where an Action Cache lookup was answered.

/// Tier at which an Action Cache lookup was satisfied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionCacheHitTier {
    /// Hit in the in-memory L1 cache.
    L1,
    /// Hit in the persistent L2 cache.
    L2,
    /// Hit in the object store shared by every server.
    Remote,
    /// Miss in both caches.
    Miss,
}
