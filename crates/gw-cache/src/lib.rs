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
