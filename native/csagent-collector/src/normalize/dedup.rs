//! Bounded event deduplication cache shared by memory scanning and startup.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

/// A thread-safe FIFO-bounded set of event IDs.
#[derive(Debug)]
pub struct SeenCache {
    inner: Mutex<SeenInner>,
    capacity: usize,
}

#[derive(Debug)]
struct SeenInner {
    set: HashSet<String>,
    queue: VecDeque<String>,
}

impl SeenCache {
    /// Create a cache retaining at most `capacity` recent IDs.
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(SeenInner {
                set: HashSet::new(),
                queue: VecDeque::new(),
            }),
            capacity: capacity.max(1),
        }
    }

    /// Insert an ID and return true only for the first occurrence.
    pub fn try_add(&self, event_id: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !inner.set.insert(event_id.to_string()) {
            return false;
        }
        inner.queue.push_back(event_id.to_string());
        while inner.queue.len() > self.capacity {
            if let Some(oldest) = inner.queue.pop_front() {
                inner.set.remove(&oldest);
            }
        }
        true
    }

    /// Whether an ID has already been observed.
    pub fn contains(&self, event_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set
            .contains(event_id)
    }

    /// Number of IDs currently retained.
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue
            .len()
    }

    /// Whether no IDs are retained.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_then_evicts_oldest_ids() {
        let cache = SeenCache::new(2);

        assert!(cache.try_add("a"));
        assert!(cache.try_add("b"));
        assert!(!cache.try_add("a"));
        assert!(cache.try_add("c"));
        assert!(!cache.try_add("c"));
        // `a` was evicted, so it can be observed again.
        assert!(cache.try_add("a"));
        assert_eq!(cache.len(), 2);
    }
}
