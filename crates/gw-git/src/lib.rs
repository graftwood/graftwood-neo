//! Git Protocol v2 (`ls-refs`, `fetch` with `packfile-uri`, `receive-pack`) state machine.
//!
//! Incorporates Pando's trunk-only base advertisement on push and Scion's scoped `ls-refs`
//! prefix visibility to avoid global ref scans.

use gw_core::{FetchPlan, MetaStore, PackId, RefName, RepoId, Result, VersionSeq, plan_covers};

/// Generates immutable HTTP `packfile-uri` entries for a planned Git Protocol v2 fetch.
#[derive(Debug, Clone)]
pub struct PackfileUriResponse {
    pub uris: Vec<PackfileUriEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackfileUriEntry {
    pub pack_id: PackId,
    pub url: String,
}

/// Plans a `packfile-uri` fetch response for `(repo_id, ref_name)` from `have_seq` to `want_seq`.
pub fn plan_fetch_uris(
    meta: &dyn MetaStore,
    cache_base_url: &str,
    repo_id: &RepoId,
    ref_name: &RefName,
    have_seq: VersionSeq,
    want_seq: VersionSeq,
) -> Result<PackfileUriResponse> {
    let covers = meta.list_covers_in_range(repo_id, ref_name, have_seq, want_seq)?;
    let plan: FetchPlan = plan_covers(have_seq, want_seq, &covers)?;
    let base = cache_base_url.trim_end_matches('/');

    let uris = plan
        .packs
        .into_iter()
        .map(|pack_id| {
            let url = format!("{base}/packs/{pack_id}");
            PackfileUriEntry { pack_id, url }
        })
        .collect();

    Ok(PackfileUriResponse { uris })
}
