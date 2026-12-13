//! Graftwood Neo server entrypoint (Phase 0 scaffold).
//!
//! Phase 1 will wire the async HTTP/Git Protocol v2 server (`axum`/`hyper` + `gix`),
//! SQLite metadata store, and background compaction/derived worker loops.

use gw_cache::{CachePolicy, PackCache};
use gw_compactor::CompactionPolicy;
use gw_derived::DerivedRegistry;
use gw_meta::InMemoryMetaStore;
use gw_store::InMemoryBlobStore;

fn main() {
    let _meta = InMemoryMetaStore::new();
    let blobs = InMemoryBlobStore::new();
    let _cache = PackCache::new(&blobs, CachePolicy::default());
    let _compaction = CompactionPolicy::default();
    let _derived = DerivedRegistry::new();

    println!(
        "graftwood-neo server scaffold initialized (Pando core + Scion operational patterns)."
    );
}
