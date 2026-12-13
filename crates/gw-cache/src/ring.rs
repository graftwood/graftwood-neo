//! Consistent-hashing ring for routing immutable packfile requests across regional cache peers.

use std::collections::BTreeMap;

use gw_core::PackId;
use sha2::{Digest, Sha256};

/// Consistent-hashing ring with configurable virtual nodes per peer.
#[derive(Debug, Clone)]
pub struct ConsistentHashRing {
    vnodes_per_peer: usize,
    ring: BTreeMap<u64, String>,
}

impl ConsistentHashRing {
    pub fn new(vnodes_per_peer: usize) -> Self {
        Self {
            vnodes_per_peer: vnodes_per_peer.max(1),
            ring: BTreeMap::new(),
        }
    }

    pub fn add_peer(&mut self, peer: impl Into<String>) {
        let peer = peer.into();
        for i in 0..self.vnodes_per_peer {
            let key = hash_u64(&format!("{peer}#{i}"));
            self.ring.insert(key, peer.clone());
        }
    }

    pub fn remove_peer(&mut self, peer: &str) {
        self.ring.retain(|_, v| v != peer);
    }

    /// Routes `pack_id` deterministically to its owning regional cache peer.
    pub fn route(&self, pack_id: &PackId) -> Option<&str> {
        if self.ring.is_empty() {
            return None;
        }
        let h = hash_u64(pack_id.as_str());
        self.ring
            .range(h..)
            .next()
            .or_else(|| self.ring.iter().next())
            .map(|(_, peer)| peer.as_str())
    }
}

fn hash_u64(input: &str) -> u64 {
    let digest = Sha256::digest(input.as_bytes());
    u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn ring_distributes_keys_and_minimizes_remapping() {
        let mut ring = ConsistentHashRing::new(64);
        ring.add_peer("cache-a:8081");
        ring.add_peer("cache-b:8081");
        ring.add_peer("cache-c:8081");

        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut initial_map = Vec::new();
        for i in 0..300u64 {
            let id = PackId::from_hex(format!("{i:064x}")).unwrap();
            let peer = ring.route(&id).unwrap().to_string();
            *counts.entry(peer.clone()).or_default() += 1;
            initial_map.push((id, peer));
        }
        // Every peer should own a healthy slice of keys.
        assert_eq!(counts.len(), 3);
        for &c in counts.values() {
            assert!(c > 40, "expected balanced ring, got count {c}");
        }

        // Adding a 4th peer should keep >60% of keys on their original peer.
        ring.add_peer("cache-d:8081");
        let unchanged = initial_map
            .iter()
            .filter(|(id, old_peer)| ring.route(id) == Some(old_peer.as_str()))
            .count();
        assert!(
            unchanged > 180,
            "expected minimal remapping, kept {unchanged}/300"
        );
    }
}
