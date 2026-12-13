//! 256-bit Changed-Path Bloom filter per commit (Scion-inspired recursive derived index).
//!
//! Enables $O(1)$ negative filtering for path-history queries (`git log -- path/to/file`)
//! without unpacking trees on every commit.

use sha2::{Digest, Sha256};

/// Compact 256-bit Bloom filter over modified file paths and their parent directories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangedPathBloom {
    bits: [u64; 4],
}

impl ChangedPathBloom {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a file path and all of its parent directory prefixes (e.g., `a/b/c.rs` -> `a`, `a/b`, `a/b/c.rs`).
    pub fn insert_path(&mut self, path: &str) {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return;
        }
        self.insert_raw(trimmed);
        let mut current = trimmed;
        while let Some((parent, _)) = current.rsplit_once('/') {
            self.insert_raw(parent);
            current = parent;
        }
    }

    /// Returns `false` if `path` definitely did NOT change in this commit, or `true` if it may have.
    pub fn might_contain(&self, path: &str) -> bool {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            return true;
        }
        for bit in probe_bits(trimmed) {
            let word = (bit / 64) as usize;
            let offset = bit % 64;
            if (self.bits[word] & (1u64 << offset)) == 0 {
                return false;
            }
        }
        true
    }

    fn insert_raw(&mut self, key: &str) {
        for bit in probe_bits(key) {
            let word = (bit / 64) as usize;
            let offset = bit % 64;
            self.bits[word] |= 1u64 << offset;
        }
    }
}

fn probe_bits(key: &str) -> [u8; 4] {
    let digest = Sha256::digest(key.as_bytes());
    [digest[0], digest[1], digest[2], digest[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bloom_tracks_paths_and_parent_directories() {
        let mut bloom = ChangedPathBloom::new();
        bloom.insert_path("crates/gw-server/src/lib.rs");

        assert!(bloom.might_contain("crates/gw-server/src/lib.rs"));
        assert!(bloom.might_contain("crates/gw-server/src"));
        assert!(bloom.might_contain("crates/gw-server"));
        assert!(bloom.might_contain("crates"));
        assert!(!bloom.might_contain("docs/unrelated.md"));
    }
}
