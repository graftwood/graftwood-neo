//! Distributed compaction lease coordination so multiple compactor replicas
//! never duplicate work on the same `(repo_id, ref_name, level, start_seq, end_seq)`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gw_core::{RefName, RepoId, VersionSeq};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LeaseKey {
    pub repo_id: RepoId,
    pub ref_name: RefName,
    pub level: u8,
    pub start_seq: VersionSeq,
    pub end_seq: VersionSeq,
}

/// Trait for acquiring and releasing exclusive compaction leases across replicas.
pub trait LeaseManager: Send + Sync {
    fn try_acquire(&self, key: &LeaseKey, holder: &str, ttl: Duration) -> bool;
    fn release(&self, key: &LeaseKey, holder: &str);
}

struct LeaseEntry {
    holder: String,
    expires_at: Instant,
}

/// Thread-safe in-memory `LeaseManager` for single-node deployments and simulation.
#[derive(Default)]
pub struct InMemoryLeaseManager {
    leases: Mutex<HashMap<LeaseKey, LeaseEntry>>,
}

impl InMemoryLeaseManager {
    pub fn new() -> Self {
        Self::default()
    }
}

impl LeaseManager for InMemoryLeaseManager {
    fn try_acquire(&self, key: &LeaseKey, holder: &str, ttl: Duration) -> bool {
        let mut map = self.leases.lock().unwrap();
        let now = Instant::now();
        if let Some(existing) = map.get(key)
            && existing.expires_at > now
            && existing.holder != holder
        {
            return false;
        }
        map.insert(
            key.clone(),
            LeaseEntry {
                holder: holder.to_string(),
                expires_at: now + ttl,
            },
        );
        true
    }

    fn release(&self, key: &LeaseKey, holder: &str) {
        let mut map = self.leases.lock().unwrap();
        if map.get(key).is_some_and(|e| e.holder == holder) {
            map.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key() -> LeaseKey {
        LeaseKey {
            repo_id: RepoId::new("repo"),
            ref_name: RefName::new("refs/heads/main").unwrap(),
            level: 1,
            start_seq: 1,
            end_seq: 4,
        }
    }

    #[test]
    fn exclusive_lease_blocks_second_replica_until_released() {
        let mgr = InMemoryLeaseManager::new();
        let key = sample_key();
        assert!(mgr.try_acquire(&key, "worker-1", Duration::from_secs(30)));
        assert!(!mgr.try_acquire(&key, "worker-2", Duration::from_secs(30)));
        mgr.release(&key, "worker-1");
        assert!(mgr.try_acquire(&key, "worker-2", Duration::from_secs(30)));
    }
}
