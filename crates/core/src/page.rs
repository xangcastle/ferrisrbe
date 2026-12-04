//! Pages of server-sorted listings.

use serde::{Deserialize, Serialize};

/// Upper bound on the page size of every paginated listing.
pub const MAX_PAGE_SIZE: usize = 500;

/// One page of a server-sorted listing; `total` counts every match, not only
/// the items on this page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page<T> {
    pub total: usize,
    pub items: Vec<T>,
}

impl<T> Page<T> {
    /// The `limit` items of `items` after the first `offset`. `limit` is
    /// clamped to `1..=MAX_PAGE_SIZE`.
    pub fn slice(items: Vec<T>, limit: usize, offset: usize) -> Self {
        Self {
            total: items.len(),
            items: items
                .into_iter()
                .skip(offset)
                .take(limit.clamp(1, MAX_PAGE_SIZE))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thousand() -> Vec<usize> {
        (0..1000).collect()
    }

    #[test]
    fn an_oversized_or_zero_limit_is_clamped() {
        let page = Page::slice(thousand(), 10_000, 0);
        assert_eq!(page.items, (0..MAX_PAGE_SIZE).collect::<Vec<_>>());
        assert_eq!(Page::slice(thousand(), 0, 0).items, vec![0]);
    }

    #[test]
    fn a_page_starts_at_the_offset() {
        let page = Page::slice(thousand(), 10, 15);
        assert_eq!(page.total, 1000);
        assert_eq!(page.items, (15..25).collect::<Vec<_>>());
    }

    #[test]
    fn a_page_past_the_end_is_empty_but_keeps_the_total() {
        let page = Page::slice(thousand(), 10, 2_000);
        assert_eq!(page.total, 1000);
        assert!(page.items.is_empty());
    }
}
