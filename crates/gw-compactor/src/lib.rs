//! LSM-style background cover compaction policy (`L0` -> `L1..L4`), lease coordination,
//! and safe garbage collection.
//!
//! Covers form a geometric skip-list over a ref's version history so fetch planning runs in
//! $O(\log \Delta)$ metadata reads without dynamic server-side repacking.

pub mod gc;
pub mod lease;

use std::time::Duration;

use gw_core::{BlobStore, Cover, MetaStore, RefName, RepoId, Result, VersionSeq, plan_covers};
use gw_pack::merge_packs;

pub use gc::{GcPolicy, GcReport, collect_garbage};
pub use lease::{InMemoryLeaseManager, LeaseKey, LeaseManager};

/// Defines geometric fanout for each cover level (e.g., fanout 4 => L1=4, L2=16, L3=64, L4=256).
#[derive(Debug, Clone, Copy)]
pub struct CompactionPolicy {
    pub fanout: u64,
    pub max_level: u8,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            fanout: 4,
            max_level: 4,
        }
    }
}

/// A candidate range `[start_seq, end_seq]` ready to be compacted into a `target_level` cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionJob {
    pub target_level: u8,
    pub start_seq: VersionSeq,
    pub end_seq: VersionSeq,
}

impl CompactionPolicy {
    /// Span size (in ref versions) of a single cover at `level`.
    pub fn span_for_level(&self, level: u8) -> u64 {
        self.fanout.saturating_pow(level as u32)
    }

    /// Identify aligned cover windows up to `latest_seq` that are not yet materialized.
    pub fn find_missing_covers(
        &self,
        latest_seq: VersionSeq,
        existing_covers: &[Cover],
    ) -> Vec<CompactionJob> {
        let mut jobs = Vec::new();
        for level in 1..=self.max_level {
            let span = self.span_for_level(level);
            if span == 0 || latest_seq < span {
                continue;
            }
            let mut start = 1;
            while start + span - 1 <= latest_seq {
                let end = start + span - 1;
                let already_exists = existing_covers
                    .iter()
                    .any(|c| c.level == level && c.start_seq == start && c.end_seq == end);
                if !already_exists {
                    jobs.push(CompactionJob {
                        target_level: level,
                        start_seq: start,
                        end_seq: end,
                    });
                }
                start += span;
            }
        }
        jobs
    }
}

/// Runs one compaction pass for `(repo_id, ref_name)` with optional distributed lease coordination,
/// materializing any missing aligned covers (`L1..max_level`).
pub fn compact_ref_with_leases(
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    policy: &CompactionPolicy,
    leases: Option<(&dyn LeaseManager, &str, Duration)>,
    repo_id: &RepoId,
    ref_name: &RefName,
) -> Result<usize> {
    let Some(latest) = meta.get_latest_ref(repo_id, ref_name)? else {
        return Ok(0);
    };
    let mut existing = meta.list_covers_in_range(repo_id, ref_name, 0, latest.seq)?;
    let jobs = policy.find_missing_covers(latest.seq, &existing);
    let mut created = 0usize;

    for job in jobs {
        let lease_key = LeaseKey {
            repo_id: repo_id.clone(),
            ref_name: ref_name.clone(),
            level: job.target_level,
            start_seq: job.start_seq,
            end_seq: job.end_seq,
        };
        if let Some((mgr, holder, ttl)) = leases
            && !mgr.try_acquire(&lease_key, holder, ttl)
        {
            continue;
        }

        let lower_covers: Vec<Cover> = existing
            .iter()
            .filter(|c| c.level < job.target_level)
            .cloned()
            .collect();
        let plan = plan_covers(job.start_seq - 1, job.end_seq, &lower_covers)?;
        if !plan.packs.is_empty() {
            let raw_packs: Vec<Vec<u8>> = plan
                .packs
                .iter()
                .map(|id| blobs.get_pack(id))
                .collect::<Result<Vec<_>>>()?;
            let slices: Vec<&[u8]> = raw_packs.iter().map(|v| v.as_slice()).collect();

            let (merged_bytes, validated) = merge_packs(&slices)?;
            blobs.put_pack(&validated.pack_id, &merged_bytes)?;

            let cover = Cover {
                repo_id: repo_id.clone(),
                ref_name: ref_name.clone(),
                level: job.target_level,
                start_seq: job.start_seq,
                end_seq: job.end_seq,
                pack_id: validated.pack_id,
                byte_size: validated.byte_size,
                object_count: validated.object_count,
            };
            meta.put_cover(cover.clone())?;
            existing.push(cover);
            created += 1;
        }

        if let Some((mgr, holder, _)) = leases {
            mgr.release(&lease_key, holder);
        }
    }

    Ok(created)
}

/// Convenience wrapper running one compaction pass without external lease coordination.
pub fn compact_ref_once(
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    policy: &CompactionPolicy,
    repo_id: &RepoId,
    ref_name: &RefName,
) -> Result<usize> {
    compact_ref_with_leases(meta, blobs, policy, None, repo_id, ref_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_core::{PackId, RepoId};

    #[test]
    fn policy_finds_geometric_missing_covers() {
        let policy = CompactionPolicy {
            fanout: 4,
            max_level: 2,
        };
        assert_eq!(policy.span_for_level(1), 4);
        assert_eq!(policy.span_for_level(2), 16);

        // At seq 16 with no covers yet, expect 4 L1 covers + 1 L2 cover.
        let jobs = policy.find_missing_covers(16, &[]);
        assert_eq!(jobs.len(), 5);
        assert_eq!(
            jobs[0],
            CompactionJob {
                target_level: 1,
                start_seq: 1,
                end_seq: 4
            }
        );
        assert_eq!(
            jobs[4],
            CompactionJob {
                target_level: 2,
                start_seq: 1,
                end_seq: 16
            }
        );

        // If L1 [1..4] already exists, it should not be scheduled again.
        let existing = vec![Cover {
            repo_id: RepoId::new("r"),
            ref_name: RefName::new("refs/heads/main").unwrap(),
            level: 1,
            start_seq: 1,
            end_seq: 4,
            pack_id: PackId::from_hex(format!("{:064x}", 1)).unwrap(),
            byte_size: 10,
            object_count: 1,
        }];
        let remaining = policy.find_missing_covers(16, &existing);
        assert_eq!(remaining.len(), 4);
    }
}
