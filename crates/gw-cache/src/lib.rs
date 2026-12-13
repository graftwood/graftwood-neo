//! Express-style immutable packfile HTTP cache + Scion-inspired failure-domain isolation.
//!
//! Phase 2 will add async HTTP serving, consistent-hashing ring routing, singleflight
//! request coalescing, and strict circuit breaking (`503 Retry-After` instead of origin stampede).

use gw_core::{BlobStore, PackId, Result};

/// Configuration for failure-domain isolation (Scion lesson).
#[derive(Debug, Clone, Copy)]
pub struct CachePolicy {
    /// Maximum consecutive origin errors before tripping the circuit breaker.
    pub error_threshold: u32,
    /// Suggested client retry backoff in seconds when isolated.
    pub retry_after_secs: u64,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            error_threshold: 5,
            retry_after_secs: 2,
        }
    }
}

/// Minimal synchronous cache facade over a `BlobStore` (placeholder for async Express tier).
pub struct PackCache<'a> {
    origin: &'a dyn BlobStore,
    pub policy: CachePolicy,
}

impl<'a> PackCache<'a> {
    pub fn new(origin: &'a dyn BlobStore, policy: CachePolicy) -> Self {
        Self { origin, policy }
    }

    pub fn fetch_pack(&self, pack_id: &PackId) -> Result<Vec<u8>> {
        self.origin.get_pack(pack_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_core::GwError;
    use std::collections::HashMap;
    use std::sync::RwLock;

    struct DummyStore(RwLock<HashMap<PackId, Vec<u8>>>);

    impl BlobStore for DummyStore {
        fn put_pack(&self, pack_id: &PackId, bytes: &[u8]) -> Result<()> {
            self.0
                .write()
                .unwrap()
                .insert(pack_id.clone(), bytes.to_vec());
            Ok(())
        }
        fn get_pack(&self, pack_id: &PackId) -> Result<Vec<u8>> {
            self.0
                .read()
                .unwrap()
                .get(pack_id)
                .cloned()
                .ok_or_else(|| GwError::PackNotFound(pack_id.clone()))
        }
        fn exists(&self, pack_id: &PackId) -> Result<bool> {
            Ok(self.0.read().unwrap().contains_key(pack_id))
        }
    }

    #[test]
    fn cache_fetches_existing_pack_and_errors_on_missing() {
        let store = DummyStore(RwLock::new(HashMap::new()));
        let id = PackId::from_hex(format!("{:064x}", 7)).unwrap();
        let missing = PackId::from_hex(format!("{:064x}", 8)).unwrap();
        store.put_pack(&id, b"immutable-pack").unwrap();

        let cache = PackCache::new(&store, CachePolicy::default());
        assert_eq!(cache.fetch_pack(&id).unwrap(), b"immutable-pack");
        assert!(matches!(
            cache.fetch_pack(&missing),
            Err(GwError::PackNotFound(_))
        ));
    }
}
