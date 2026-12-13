//! Safe garbage collection for superseded lower-level covers and orphaned push packs.
//!
//! Safety invariant: GC NEVER deletes any packfile still referenced by:
//! 1. Any live cover in `MetaStore` (including the highest-level covers spanning history).
//! 2. Any version within the `retain_recent_versions` grace window.
//! 3. Any active fetch lease in `GcPolicy::active_fetch_packs`.

use std::collections::HashSet;

use gw_core::{BlobStore, Cover, MetaStore, PackId, RepoId, Result, VersionSeq};

#[derive(Debug, Clone)]
pub struct GcPolicy {
    /// Number of most recent versions per ref whose L0/lower-level covers are always retained.
    pub retain_recent_versions: VersionSeq,
    /// Packfiles currently pinned by in-flight client fetches.
    pub active_fetch_packs: HashSet<PackId>,
}

impl Default for GcPolicy {
    fn default() -> Self {
        Self {
            retain_recent_versions: 8,
            active_fetch_packs: HashSet::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    pub deleted_covers: usize,
    pub deleted_packs: usize,
}

/// Prunes superseded lower-level covers beyond the grace window and deletes unreferenced
/// (or crashed-push orphaned) packfiles from `BlobStore`.
pub fn collect_garbage(
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    repo_id: &RepoId,
    policy: &GcPolicy,
) -> Result<GcReport> {
    let refs = meta.list_refs_with_prefix(repo_id, "refs/")?;
    let mut live_packs: HashSet<PackId> = policy.active_fetch_packs.clone();
    let mut deleted_covers = 0usize;

    for rv in &refs {
        let covers = meta.list_covers_in_range(repo_id, &rv.ref_name, 0, rv.seq)?;
        let grace_cutoff = rv.seq.saturating_sub(policy.retain_recent_versions);

        // Identify covers strictly superseded by a higher-level cover completely containing them
        // and ending at or before `grace_cutoff`.
        let mut to_delete: Vec<&Cover> = Vec::new();
        for c in &covers {
            let strictly_covered = covers.iter().any(|higher| {
                higher.level > c.level
                    && higher.start_seq <= c.start_seq
                    && higher.end_seq >= c.end_seq
            });
            if strictly_covered
                && c.end_seq <= grace_cutoff
                && !policy.active_fetch_packs.contains(&c.pack_id)
            {
                to_delete.push(c);
            } else {
                live_packs.insert(c.pack_id.clone());
            }
        }

        for c in to_delete {
            if meta.delete_cover(repo_id, &c.ref_name, c.level, c.start_seq, c.end_seq)? {
                deleted_covers += 1;
            }
        }
    }

    // Delete any packfile in BlobStore not referenced by any remaining live cover or lease.
    let mut deleted_packs = 0usize;
    for pack_id in blobs.list_pack_ids()? {
        if !live_packs.contains(&pack_id) && blobs.delete_pack(&pack_id)? {
            deleted_packs += 1;
        }
    }

    Ok(GcReport {
        deleted_covers,
        deleted_packs,
    })
}
