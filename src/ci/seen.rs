//! The revision heads this process took on, so each is checked once while
//! it runs; a bounded set, as `ferris-ci` lives for weeks.

use std::collections::{HashSet, VecDeque};

/// Heads remembered before the oldest are forgotten. A forgotten head that
/// comes back is checked again, and its report found on the patch.
pub const CAPACITY: usize = 10_000;

/// Keys taken, forgetting the oldest beyond a capacity.
pub struct Seen {
    keys: HashSet<String>,
    order: VecDeque<String>,
    capacity: usize,
}

impl Seen {
    pub fn new(capacity: usize) -> Self {
        Self {
            keys: HashSet::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    /// Takes `key`: `false` when it is already taken.
    pub fn take(&mut self, key: &str) -> bool {
        if !self.keys.insert(key.to_string()) {
            return false;
        }
        self.order.push_back(key.to_string());
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.keys.remove(&oldest);
            }
        }
        true
    }

    /// Gives `key` back, so the next check of it runs again.
    pub fn release(&mut self, key: &str) {
        if self.keys.remove(key) {
            self.order.retain(|taken| taken != key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_taken_once_until_it_is_released() {
        let mut seen = Seen::new(8);
        assert!(seen.take("a"));
        assert!(!seen.take("a"));
        seen.release("a");
        assert!(seen.take("a"));
    }

    #[test]
    fn the_oldest_keys_are_forgotten_beyond_the_capacity() {
        let mut seen = Seen::new(2);
        assert!(seen.take("a"));
        assert!(seen.take("b"));
        assert!(seen.take("c"));
        assert_eq!(seen.keys.len(), 2);
        assert!(seen.take("a"), "the oldest was forgotten");
        assert!(!seen.take("c"));
    }

    #[test]
    fn a_key_taken_again_after_its_release_counts_as_the_newest() {
        let mut seen = Seen::new(2);
        seen.take("a");
        seen.take("b");
        seen.release("a");
        assert!(seen.take("a"));
        assert!(!seen.take("a"), "its earlier place does not forget it");
        assert!(seen.take("c"));
        assert!(!seen.take("a"), "b was the oldest");
        assert!(seen.take("b"));
    }
}
