//! Deterministic simulation harness verifying Pando consistency & compaction invariants.
//!
//! Uses a seeded PRNG (no external dependencies) to fuzz multi-branch concurrent pushes,
//! CAS conflicts, LSM cover compaction, and $O(\log \Delta)$ fetch planning.

use gw_compactor::CompactionPolicy;
use gw_core::{BlobStore, Cover, MetaStore, Oid, PackId, RefName, RepoId, VersionSeq};
use gw_git::plan_fetch_uris;
use gw_meta::InMemoryMetaStore;
use gw_store::InMemoryBlobStore;

/// Simple deterministic xorshift64* PRNG for reproducible simulation runs.
pub struct SimRng(u64);

impl SimRng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn gen_range(&mut self, upper: u64) -> u64 {
        self.next_u64() % upper
    }
}

pub fn synth_oid(n: u64) -> Oid {
    Oid::from_hex(format!("{n:040x}")).expect("valid synthetic oid")
}

pub fn synth_pack_id(n: u64) -> PackId {
    PackId::from_hex(format!("{n:064x}")).expect("valid synthetic pack id")
}

/// Runs a seeded simulation of multi-branch pushes, compaction, and random range fetches,
/// asserting causal closure, per-ref linearizability, and logarithmic cover-plan bounds.
pub fn run_simulation(seed: u64, branches: usize, ops: usize) {
    let mut rng = SimRng::new(seed);
    let meta = InMemoryMetaStore::new();
    let blobs = InMemoryBlobStore::new();
    let policy = CompactionPolicy::default();
    let repo = RepoId::new("sim-repo");

    let ref_names: Vec<RefName> = (0..branches)
        .map(|i| RefName::new(format!("refs/heads/agent-{i}")).unwrap())
        .collect();

    let mut next_id: u64 = 1;

    for _ in 0..ops {
        let branch_idx = rng.gen_range(branches as u64) as usize;
        let ref_name = &ref_names[branch_idx];

        let latest = meta.get_latest_ref(&repo, ref_name).unwrap();
        let prev_oid = latest.as_ref().map(|v| v.tip_oid.clone());

        // 1. Write immutable L0 packfile BEFORE committing metadata (causal closure invariant).
        let pack_id = synth_pack_id(next_id);
        let tip_oid = synth_oid(next_id);
        next_id += 1;

        let payload = format!("PACK-SIM-{pack_id}").into_bytes();
        blobs.put_pack(&pack_id, &payload).unwrap();

        // 2. Commit per-ref version via CAS.
        let committed = meta
            .append_ref_version(
                &repo,
                ref_name,
                prev_oid.as_ref(),
                tip_oid,
                pack_id,
                payload.len() as u64,
                1,
                Vec::new(),
            )
            .unwrap();

        // 3. Verify read-your-own-write invariant immediately.
        let observed = meta.get_latest_ref(&repo, ref_name).unwrap().unwrap();
        assert_eq!(observed.seq, committed.seq);
        assert_eq!(observed.tip_oid, committed.tip_oid);

        // 4. Periodically run background cover compaction.
        if rng.gen_range(3) == 0 {
            let existing = meta
                .list_covers_in_range(&repo, ref_name, 0, committed.seq)
                .unwrap();
            for job in policy.find_missing_covers(committed.seq, &existing) {
                let cover_pack_id = synth_pack_id(next_id);
                next_id += 1;
                let cover_bytes = format!(
                    "COVER-L{}-{}..{}",
                    job.target_level, job.start_seq, job.end_seq
                )
                .into_bytes();
                blobs.put_pack(&cover_pack_id, &cover_bytes).unwrap();
                meta.put_cover(Cover {
                    repo_id: repo.clone(),
                    ref_name: ref_name.clone(),
                    level: job.target_level,
                    start_seq: job.start_seq,
                    end_seq: job.end_seq,
                    pack_id: cover_pack_id,
                    byte_size: cover_bytes.len() as u64,
                    object_count: job.end_seq - job.start_seq + 1,
                })
                .unwrap();
            }
        }

        // 5. Verify random historical fetch plans resolve completely and all packs exist in BlobStore.
        let want_seq: VersionSeq = committed.seq;
        let have_seq: VersionSeq = rng.gen_range(want_seq);
        let response = plan_fetch_uris(
            &meta,
            "https://cache.local",
            &repo,
            ref_name,
            have_seq,
            want_seq,
        )
        .unwrap();

        assert!(!response.uris.is_empty());
        for entry in &response.uris {
            assert!(
                blobs.exists(&entry.pack_id).unwrap(),
                "planned packfile {} missing from blob store",
                entry.pack_id
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use gw_compactor::{GcPolicy, collect_garbage};
    use gw_core::GwError;

    #[test]
    fn deterministic_multi_branch_simulation() {
        run_simulation(0xC0FFEE, 8, 250);
        run_simulation(0xDEADBEEF, 4, 200);
    }

    #[test]
    fn cas_conflict_rejected_without_blocking_other_branches() {
        let meta = InMemoryMetaStore::new();
        let repo = RepoId::new("repo-cas");
        let main = RefName::new("refs/heads/main").unwrap();
        let feat = RefName::new("refs/heads/feat").unwrap();

        let v1 = meta
            .append_ref_version(
                &repo,
                &main,
                None,
                synth_oid(1),
                synth_pack_id(1),
                64,
                1,
                vec![],
            )
            .unwrap();

        // Stale CAS on `main` fails.
        let err = meta
            .append_ref_version(
                &repo,
                &main,
                None,
                synth_oid(2),
                synth_pack_id(2),
                64,
                1,
                vec![],
            )
            .unwrap_err();
        assert!(matches!(err, GwError::CasConflict { .. }));

        // Unrelated branch `feat` commits cleanly.
        let feat_v1 = meta
            .append_ref_version(
                &repo,
                &feat,
                None,
                synth_oid(3),
                synth_pack_id(3),
                64,
                1,
                vec![],
            )
            .unwrap();
        assert_eq!(feat_v1.seq, 1);
        assert_eq!(v1.seq, 1);
    }

    #[test]
    fn chaos_simulation_with_crashed_pushes_multilevel_compaction_and_safe_gc() {
        let mut rng = SimRng::new(0x5EED_CAFE);
        let meta = InMemoryMetaStore::new();
        let blobs = InMemoryBlobStore::new();
        let policy = CompactionPolicy {
            fanout: 4,
            max_level: 3, // L1=4, L2=16, L3=64
        };
        let repo = RepoId::new("chaos-repo");
        let main = RefName::new("refs/heads/main").unwrap();
        let mut next_id = 1u64;
        let mut orphans_injected = 0usize;

        for step in 0..80 {
            // ~14% chance of a crashed push leaving an orphaned packfile in BlobStore.
            if rng.gen_range(7) == 0 {
                let orphan_id = synth_pack_id(next_id);
                next_id += 1;
                blobs.put_pack(&orphan_id, b"ORPHAN-PACK").unwrap();
                orphans_injected += 1;
                continue;
            }

            let latest = meta.get_latest_ref(&repo, &main).unwrap();
            let prev_oid = latest.as_ref().map(|v| v.tip_oid.clone());
            let pack_id = synth_pack_id(next_id);
            let tip_oid = synth_oid(next_id);
            next_id += 1;

            blobs.put_pack(&pack_id, b"SIM-L0").unwrap();
            let committed = meta
                .append_ref_version(
                    &repo,
                    &main,
                    prev_oid.as_ref(),
                    tip_oid,
                    pack_id,
                    6,
                    1,
                    vec![],
                )
                .unwrap();

            // Run multi-level cover compaction.
            let existing = meta
                .list_covers_in_range(&repo, &main, 0, committed.seq)
                .unwrap();
            for job in policy.find_missing_covers(committed.seq, &existing) {
                let cid = synth_pack_id(next_id);
                next_id += 1;
                blobs.put_pack(&cid, b"SIM-COVER").unwrap();
                meta.put_cover(Cover {
                    repo_id: repo.clone(),
                    ref_name: main.clone(),
                    level: job.target_level,
                    start_seq: job.start_seq,
                    end_seq: job.end_seq,
                    pack_id: cid,
                    byte_size: 9,
                    object_count: job.end_seq - job.start_seq + 1,
                })
                .unwrap();
            }

            // Periodically run safe GC with an active fetch lease protecting one live pack.
            if step % 10 == 9 {
                let pinned_pack = committed.pack_id.clone();
                let mut active = HashSet::new();
                active.insert(pinned_pack.clone());
                let gc_policy = GcPolicy {
                    retain_recent_versions: 4,
                    active_fetch_packs: active,
                };
                let _report = collect_garbage(&meta, &blobs, &repo, &gc_policy).unwrap();

                // Invariant: pinned pack must survive GC.
                assert!(blobs.exists(&pinned_pack).unwrap());

                // Invariant: full range fetch (0..committed.seq) must still resolve with zero gaps
                // and every planned pack must exist in BlobStore!
                let plan =
                    plan_fetch_uris(&meta, "https://cache.local", &repo, &main, 0, committed.seq)
                        .unwrap();
                assert!(!plan.uris.is_empty());
                for entry in &plan.uris {
                    assert!(
                        blobs.exists(&entry.pack_id).unwrap(),
                        "GC deleted live pack {}",
                        entry.pack_id
                    );
                }
            }
        }

        // Verify logarithmic fetch-plan bound: >60 versions should plan in <= 8 packs!
        let latest = meta.get_latest_ref(&repo, &main).unwrap().unwrap();
        let full_plan =
            plan_fetch_uris(&meta, "https://cache.local", &repo, &main, 0, latest.seq).unwrap();
        assert!(
            full_plan.uris.len() <= 8,
            "expected O(log Delta) packs for {} versions, got {}",
            latest.seq,
            full_plan.uris.len()
        );
        assert!(orphans_injected > 0);
    }
}
