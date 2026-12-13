//! Streaming Git packfile validation and cover merging.
//!
//! Phase 1 will wire `gix-pack` (`gitoxide`) for full single-pass packfile framing,
//! CRC/trailer verification, and delta-aware cover merging without local repo unpacking.

use gw_core::{GwError, PackId, Result};

/// Minimal Git packfile header magic (`PACK`).
const PACK_MAGIC: &[u8; 4] = b"PACK";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPack {
    pub pack_id: PackId,
    pub version: u32,
    pub object_count: u64,
    pub byte_size: u64,
}

/// Validates a Git packfile header and computes a deterministic placeholder digest.
///
/// Phase 1 will replace the digest with SHA-256 and validate every object entry + trailer.
pub fn validate_pack_header(bytes: &[u8], pack_id: PackId) -> Result<ValidatedPack> {
    if bytes.len() < 12 || &bytes[0..4] != PACK_MAGIC {
        return Err(GwError::Storage(
            "invalid Git packfile: missing PACK header".into(),
        ));
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 && version != 3 {
        return Err(GwError::Storage(format!(
            "unsupported Git packfile version: {version}"
        )));
    }
    let object_count = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as u64;
    Ok(ValidatedPack {
        pack_id,
        version,
        object_count,
        byte_size: bytes.len() as u64,
    })
}
