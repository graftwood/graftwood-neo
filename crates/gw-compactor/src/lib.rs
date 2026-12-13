//! LSM-style background cover compaction policy (`L0` -> `L1..L4`).
//!
//! Covers form a geometric skip-list over a ref's version history so fetch planning runs in
//! $O(\log \Delta)$ metadata reads without dynamic server-side repacking.

use gw_core::{Cover, VersionSeq};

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
