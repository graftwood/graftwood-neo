//! Byte-bounded in-memory LRU cache for immutable packfile blobs.

use std::collections::HashMap;
use std::sync::Arc;

use gw_core::PackId;

struct Entry {
    data: Arc<Vec<u8>>,
    last_used: u64,
}

/// Simple byte-bounded LRU cache keyed by immutable `PackId`.
pub struct ByteLruCache {
    max_bytes: usize,
    current_bytes: usize,
    tick: u64,
    entries: HashMap<PackId, Entry>,
}

impl ByteLruCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&mut self, id: &PackId) -> Option<Arc<Vec<u8>>> {
        let entry = self.entries.get_mut(id)?;
        self.tick += 1;
        entry.last_used = self.tick;
        Some(Arc::clone(&entry.data))
    }

    pub fn insert(&mut self, id: PackId, data: Arc<Vec<u8>>) {
        let size = data.len();
        if size > self.max_bytes {
            return;
        }
        if self.entries.contains_key(&id) {
            return;
        }
        while self.current_bytes + size > self.max_bytes {
            if let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            {
                if let Some(removed) = self.entries.remove(&victim) {
                    self.current_bytes -= removed.data.len();
                }
            } else {
                break;
            }
        }
        self.tick += 1;
        self.current_bytes += size;
        self.entries.insert(
            id,
            Entry {
                data,
                last_used: self.tick,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> PackId {
        PackId::from_hex(format!("{n:064x}")).unwrap()
    }

    #[test]
    fn evicts_least_recently_used_entry_when_over_budget() {
        let mut lru = ByteLruCache::new(10);
        lru.insert(id(1), Arc::new(vec![1u8; 5]));
        lru.insert(id(2), Arc::new(vec![2u8; 5]));
        // Touch id(1) so id(2) becomes LRU.
        assert!(lru.get(&id(1)).is_some());

        lru.insert(id(3), Arc::new(vec![3u8; 5]));
        assert!(lru.get(&id(1)).is_some());
        assert!(lru.get(&id(2)).is_none());
        assert!(lru.get(&id(3)).is_some());
        assert_eq!(lru.current_bytes(), 10);
    }
}
