use crate::error::{GwError, Result};
use crate::types::{Cover, FetchPlan, VersionSeq};

/// Greedy $O(\log \Delta)$ cover planner for a single ref range `(have_seq, want_seq]`.
///
/// Given all candidate covers overlapping `(have_seq, want_seq]`, selects a minimal sequence of
/// immutable packfiles that completely covers every version from `have_seq + 1` through `want_seq`,
/// preferring covers that advance `cursor` the furthest (highest end_seq, then highest level).
pub fn plan_covers(
    have_seq: VersionSeq,
    want_seq: VersionSeq,
    candidates: &[Cover],
) -> Result<FetchPlan> {
    if want_seq <= have_seq {
        return Ok(FetchPlan { packs: Vec::new() });
    }

    let mut selected = Vec::new();
    let mut cursor = have_seq + 1;

    while cursor <= want_seq {
        // Choose a cover that starts at or before `cursor` (and does not overshoot `want_seq`
        // unless no exact cover exists—here we only pick covers <= want_seq to avoid shipping
        // future versions the client didn't ask for) and maximizes `end_seq`.
        let best = candidates
            .iter()
            .filter(|c| c.start_seq <= cursor && c.end_seq >= cursor && c.end_seq <= want_seq)
            .max_by_key(|c| (c.end_seq, c.level));

        match best {
            Some(cover) => {
                selected.push(cover.pack_id.clone());
                cursor = cover.end_seq + 1;
            }
            None => {
                return Err(GwError::IncompleteCoverChain {
                    start_seq: have_seq,
                    end_seq: want_seq,
                    gap_at: cursor,
                });
            }
        }
    }

    Ok(FetchPlan { packs: selected })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PackId, RefName, RepoId};

    fn make_cover(level: u8, start: u64, end: u64, tag: u8) -> Cover {
        let hex = format!("{:064x}", tag);
        Cover {
            repo_id: RepoId::new("repo-1"),
            ref_name: RefName::new("refs/heads/main").unwrap(),
            level,
            start_seq: start,
            end_seq: end,
            pack_id: PackId::from_hex(hex).unwrap(),
            byte_size: 100,
            object_count: 1,
        }
    }

    #[test]
    fn picks_largest_covers_over_l0() {
        let mut covers = Vec::new();
        for seq in 1..=8 {
            covers.push(make_cover(0, seq, seq, seq as u8));
        }
        // L1 covers [1..4] and [5..8]
        covers.push(make_cover(1, 1, 4, 100));
        covers.push(make_cover(1, 5, 8, 101));
        // L2 cover [1..8]
        covers.push(make_cover(2, 1, 8, 200));

        // Full range 0 -> 8 should pick the single L2 cover.
        let plan = plan_covers(0, 8, &covers).unwrap();
        assert_eq!(plan.packs.len(), 1);
        assert_eq!(plan.packs[0], make_cover(2, 1, 8, 200).pack_id);

        // Partial range 2 -> 7 should pick L1 [1..4] (covers 3..4) + L0 5,6,7.
        let plan = plan_covers(2, 7, &covers).unwrap();
        assert_eq!(plan.packs.len(), 4);
        assert_eq!(plan.packs[0], make_cover(1, 1, 4, 100).pack_id);
    }

    #[test]
    fn detects_gap_in_cover_chain() {
        let covers = vec![make_cover(0, 1, 1, 1), make_cover(0, 3, 3, 3)];
        let err = plan_covers(0, 3, &covers).unwrap_err();
        assert_eq!(
            err,
            GwError::IncompleteCoverChain {
                start_seq: 0,
                end_seq: 3,
                gap_at: 2
            }
        );
    }
}
