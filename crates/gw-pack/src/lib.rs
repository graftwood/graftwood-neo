//! Streaming Git packfile validation and LSM cover merging.
//!
//! Validates incoming `L0` Git v2 packfiles in a single pass without unpacking into a local
//! repository, and merges `L0..Lk` packs into deduplicated cover packfiles.

pub mod delta;
pub mod objects;

pub use objects::{
    ParsedCommit, TreeEntry, build_tree_hierarchy, parse_commit, parse_tree, serialize_commit,
    serialize_tree,
};

use std::collections::{HashMap, HashSet};
use std::io::Write;

use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use gw_core::{GwError, Oid, PackId, Result};
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;

const PACK_MAGIC: &[u8; 4] = b"PACK";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjectKind {
    Commit = 1,
    Tree = 2,
    Blob = 3,
    Tag = 4,
}

impl ObjectKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::Blob),
            4 => Some(Self::Tag),
            _ => None,
        }
    }

    fn git_name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPack {
    pub pack_id: PackId,
    pub version: u32,
    pub object_count: u64,
    pub byte_size: u64,
    /// Git SHA-1 OIDs of all non-delta objects discovered in the pack.
    pub object_oids: Vec<Oid>,
    /// External base OIDs referenced by `REF_DELTA` entries (for causal dependency tracking).
    pub ref_delta_bases: Vec<Oid>,
}

/// Returns a valid empty Git v2 packfile (0 objects + 20-byte SHA-1 trailer).
/// Used as the empty inline packfile in Git Protocol v2 `packfile-uri` fetch responses.
pub fn empty_pack() -> Vec<u8> {
    let mut buf = Vec::with_capacity(32);
    buf.extend_from_slice(PACK_MAGIC);
    buf.extend_from_slice(&2u32.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    let trailer = Sha1::digest(&buf);
    buf.extend_from_slice(&trailer);
    buf
}

/// Computes the Git SHA-1 object ID for `(kind, data)`.
pub fn git_object_oid(kind: ObjectKind, data: &[u8]) -> Oid {
    let mut hasher = Sha1::new();
    hasher.update(format!("{} {}\0", kind.git_name(), data.len()).as_bytes());
    hasher.update(data);
    let digest = hasher.finalize();
    Oid::from_hex(hex::encode(digest)).expect("SHA-1 hex is always valid 40-char Oid")
}

/// Computes the content-addressed SHA-256 `PackId` for raw packfile bytes.
pub fn compute_pack_id(bytes: &[u8]) -> PackId {
    let digest = Sha256::digest(bytes);
    PackId::from_hex(hex::encode(digest)).expect("SHA-256 hex is always valid 64-char PackId")
}

/// Validates a complete Git v2 packfile in a single pass:
/// - Verifies `PACK` header, version, and trailing 20-byte SHA-1 checksum.
/// - Verifies every object entry header, delta framing, and zlib stream integrity.
/// - Computes the content-addressed SHA-256 `PackId`.
pub fn validate_pack(bytes: &[u8]) -> Result<ValidatedPack> {
    if bytes.len() < 32 || &bytes[0..4] != PACK_MAGIC {
        return Err(GwError::Storage(
            "invalid Git packfile: missing PACK header or too short".into(),
        ));
    }

    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 && version != 3 {
        return Err(GwError::Storage(format!(
            "unsupported Git packfile version: {version}"
        )));
    }

    let object_count = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as u64;
    let body_end = bytes.len() - 20;

    // Verify SHA-1 trailer.
    let expected_trailer = Sha1::digest(&bytes[..body_end]);
    if expected_trailer.as_slice() != &bytes[body_end..] {
        return Err(GwError::Storage(
            "invalid Git packfile: SHA-1 trailer mismatch".into(),
        ));
    }

    let mut pos = 12usize;
    let mut object_oids = Vec::new();
    let mut ref_delta_bases = Vec::new();

    for idx in 0..object_count {
        let entry_start = pos;
        let (raw_type, expected_size) = read_entry_header(bytes, &mut pos, body_end)?;

        match raw_type {
            1..=4 => {
                let kind = ObjectKind::from_u8(raw_type).unwrap();
                let data = decompress_entry(bytes, &mut pos, body_end, expected_size)?;
                object_oids.push(git_object_oid(kind, &data));
            }
            6 => {
                // OFS_DELTA: negative offset from entry_start
                let offset = read_ofs_delta_offset(bytes, &mut pos, body_end)?;
                if offset == 0 || offset > entry_start {
                    return Err(GwError::Storage(format!(
                        "invalid OFS_DELTA offset {offset} at entry {idx}"
                    )));
                }
                let _delta = decompress_entry(bytes, &mut pos, body_end, expected_size)?;
            }
            7 => {
                // REF_DELTA: 20-byte base OID
                if pos + 20 > body_end {
                    return Err(GwError::Storage(format!(
                        "truncated REF_DELTA base OID at entry {idx}"
                    )));
                }
                let base_oid = Oid::from_hex(hex::encode(&bytes[pos..pos + 20]))?;
                pos += 20;
                ref_delta_bases.push(base_oid);
                let _delta = decompress_entry(bytes, &mut pos, body_end, expected_size)?;
            }
            other => {
                return Err(GwError::Storage(format!(
                    "invalid Git pack object type {other} at entry {idx}"
                )));
            }
        }
    }

    if pos != body_end {
        return Err(GwError::Storage(format!(
            "unexpected trailing bytes in packfile: parsed up to {pos}, trailer starts at {body_end}"
        )));
    }

    let pack_id = compute_pack_id(bytes);
    Ok(ValidatedPack {
        pack_id,
        version,
        object_count,
        byte_size: bytes.len() as u64,
        object_oids,
        ref_delta_bases,
    })
}

/// Merges multiple valid Git v2 packfiles into a single deduplicated cover packfile.
///
/// Resolves `OFS_DELTA` and intra-merge `REF_DELTA` entries to base objects, deduplicates by
/// Git OID, and preserves any external `REF_DELTA` entries whose base lives in an earlier cover.
pub fn merge_packs(packs: &[&[u8]]) -> Result<(Vec<u8>, ValidatedPack)> {
    // Full objects deduplicated by OID (preserving insertion order for determinism).
    let mut full_objects: HashMap<Oid, (ObjectKind, Vec<u8>)> = HashMap::new();
    let mut full_order: Vec<Oid> = Vec::new();
    // External REF_DELTA entries whose base is not in `full_objects`.
    let mut external_ref_deltas: Vec<(Oid, Vec<u8>)> = Vec::new();

    for &pack in packs {
        if pack.len() < 32 || &pack[0..4] != PACK_MAGIC {
            return Err(GwError::Storage("invalid input pack in merge_packs".into()));
        }
        let body_end = pack.len() - 20;
        let expected_trailer = Sha1::digest(&pack[..body_end]);
        if expected_trailer.as_slice() != &pack[body_end..] {
            return Err(GwError::Storage(
                "input pack SHA-1 trailer mismatch in merge_packs".into(),
            ));
        }
        let object_count = u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]) as u64;
        let mut pos = 12usize;

        // Track offset -> (ObjectKind, bytes) within this pack for OFS_DELTA resolution.
        let mut by_offset: HashMap<usize, (ObjectKind, Vec<u8>)> = HashMap::new();

        for _ in 0..object_count {
            let entry_start = pos;
            let (raw_type, expected_size) = read_entry_header(pack, &mut pos, body_end)?;

            match raw_type {
                1..=4 => {
                    let kind = ObjectKind::from_u8(raw_type).unwrap();
                    let data = decompress_entry(pack, &mut pos, body_end, expected_size)?;
                    let oid = git_object_oid(kind, &data);
                    by_offset.insert(entry_start, (kind, data.clone()));
                    if !full_objects.contains_key(&oid) {
                        full_objects.insert(oid.clone(), (kind, data));
                        full_order.push(oid);
                    }
                }
                6 => {
                    let offset = read_ofs_delta_offset(pack, &mut pos, body_end)?;
                    let base_pos = entry_start
                        .checked_sub(offset)
                        .ok_or_else(|| GwError::Storage("OFS_DELTA underflow".into()))?;
                    let delta_bytes = decompress_entry(pack, &mut pos, body_end, expected_size)?;
                    let (base_kind, base_data) = by_offset.get(&base_pos).ok_or_else(|| {
                        GwError::Storage(format!(
                            "OFS_DELTA base at offset {base_pos} not found in pack"
                        ))
                    })?;
                    let reconstructed = delta::apply_git_delta(base_data, &delta_bytes)?;
                    let kind = *base_kind;
                    let oid = git_object_oid(kind, &reconstructed);
                    by_offset.insert(entry_start, (kind, reconstructed.clone()));
                    if !full_objects.contains_key(&oid) {
                        full_objects.insert(oid.clone(), (kind, reconstructed));
                        full_order.push(oid);
                    }
                }
                7 => {
                    if pos + 20 > body_end {
                        return Err(GwError::Storage("truncated REF_DELTA base OID".into()));
                    }
                    let base_oid = Oid::from_hex(hex::encode(&pack[pos..pos + 20]))?;
                    pos += 20;
                    let delta_bytes = decompress_entry(pack, &mut pos, body_end, expected_size)?;
                    if let Some((base_kind, base_data)) = full_objects.get(&base_oid) {
                        let reconstructed = delta::apply_git_delta(base_data, &delta_bytes)?;
                        let kind = *base_kind;
                        let oid = git_object_oid(kind, &reconstructed);
                        by_offset.insert(entry_start, (kind, reconstructed.clone()));
                        if !full_objects.contains_key(&oid) {
                            full_objects.insert(oid.clone(), (kind, reconstructed));
                            full_order.push(oid);
                        }
                    } else {
                        external_ref_deltas.push((base_oid, delta_bytes));
                    }
                }
                other => {
                    return Err(GwError::Storage(format!(
                        "invalid pack object type {other}"
                    )));
                }
            }
        }
    }

    // Second pass: resolve any external REF_DELTA whose base appeared in a later pack.
    let mut unresolved_deltas = Vec::new();
    let mut seen_deltas: HashSet<(Oid, Vec<u8>)> = HashSet::new();
    for (base_oid, delta_bytes) in external_ref_deltas {
        if let Some((base_kind, base_data)) = full_objects.get(&base_oid) {
            let reconstructed = delta::apply_git_delta(base_data, &delta_bytes)?;
            let kind = *base_kind;
            let oid = git_object_oid(kind, &reconstructed);
            if !full_objects.contains_key(&oid) {
                full_objects.insert(oid.clone(), (kind, reconstructed));
                full_order.push(oid);
            }
        } else if seen_deltas.insert((base_oid.clone(), delta_bytes.clone())) {
            unresolved_deltas.push((base_oid, delta_bytes));
        }
    }

    // Emit merged Git v2 packfile.
    let total_objects = (full_order.len() + unresolved_deltas.len()) as u32;
    let mut out = Vec::new();
    out.extend_from_slice(PACK_MAGIC);
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&total_objects.to_be_bytes());

    for oid in &full_order {
        let (kind, data) = &full_objects[oid];
        write_entry_header(&mut out, *kind as u8, data.len());
        write_zlib(&mut out, data)?;
    }

    for (base_oid, delta_bytes) in &unresolved_deltas {
        write_entry_header(&mut out, 7, delta_bytes.len());
        let raw_oid = hex::decode(base_oid.as_str())
            .map_err(|e| GwError::Storage(format!("hex decode error: {e}")))?;
        out.extend_from_slice(&raw_oid);
        write_zlib(&mut out, delta_bytes)?;
    }

    let trailer = Sha1::digest(&out);
    out.extend_from_slice(&trailer);

    let validated = validate_pack(&out)?;
    Ok((out, validated))
}

/// Resolves `thin_packs` against objects present in `base_packs`, emitting a self-contained
/// packfile containing **only** the objects from `thin_packs` (not re-emitting `base_packs`).
///
/// This allows `L1..L4` base covers to stay offloaded via `packfile-uri` while uncompacted
/// thin `L0` packs are streamed inline without unresolved deltas during a fresh `git clone`.
pub fn resolve_thin_packs(base_packs: &[&[u8]], thin_packs: &[&[u8]]) -> Result<Vec<u8>> {
    // 1. Collect base objects from `base_packs` for delta resolution only.
    let mut base_objects: HashMap<Oid, (ObjectKind, Vec<u8>)> = HashMap::new();
    for &pack in base_packs {
        let (objs, _) = extract_pack_objects(pack, &base_objects)?;
        for (oid, entry) in objs {
            base_objects.entry(oid).or_insert(entry);
        }
    }

    // 2. Extract and resolve objects from `thin_packs` using `base_objects` + prior thin objects.
    let mut resolved_objects: HashMap<Oid, (ObjectKind, Vec<u8>)> = HashMap::new();
    let mut resolved_order: Vec<Oid> = Vec::new();
    let mut unresolved_deltas: Vec<(Oid, Vec<u8>)> = Vec::new();
    let mut seen_deltas: HashSet<(Oid, Vec<u8>)> = HashSet::new();

    for &pack in thin_packs {
        let mut lookup = base_objects.clone();
        for (k, v) in &resolved_objects {
            lookup.insert(k.clone(), v.clone());
        }
        let (objs, ext_deltas) = extract_pack_objects(pack, &lookup)?;
        for (oid, entry) in objs {
            if !resolved_objects.contains_key(&oid) {
                resolved_objects.insert(oid.clone(), entry);
                resolved_order.push(oid);
            }
        }
        for (base_oid, delta_bytes) in ext_deltas {
            if let Some((base_kind, base_data)) = resolved_objects
                .get(&base_oid)
                .or_else(|| base_objects.get(&base_oid))
            {
                let reconstructed = delta::apply_git_delta(base_data, &delta_bytes)?;
                let oid = git_object_oid(*base_kind, &reconstructed);
                if !resolved_objects.contains_key(&oid) {
                    resolved_objects.insert(oid.clone(), (*base_kind, reconstructed));
                    resolved_order.push(oid);
                }
            } else if seen_deltas.insert((base_oid.clone(), delta_bytes.clone())) {
                unresolved_deltas.push((base_oid, delta_bytes));
            }
        }
    }

    // 3. Emit packfile containing only the thin-pack objects.
    let total_objects = (resolved_order.len() + unresolved_deltas.len()) as u32;
    let mut out = Vec::new();
    out.extend_from_slice(PACK_MAGIC);
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&total_objects.to_be_bytes());

    for oid in &resolved_order {
        let (kind, data) = &resolved_objects[oid];
        write_entry_header(&mut out, *kind as u8, data.len());
        write_zlib(&mut out, data)?;
    }
    for (base_oid, delta_bytes) in &unresolved_deltas {
        write_entry_header(&mut out, 7, delta_bytes.len());
        let raw_oid = hex::decode(base_oid.as_str())
            .map_err(|e| GwError::Storage(format!("hex decode error: {e}")))?;
        out.extend_from_slice(&raw_oid);
        write_zlib(&mut out, delta_bytes)?;
    }

    let trailer = Sha1::digest(&out);
    out.extend_from_slice(&trailer);
    Ok(out)
}

/// Public wrapper extracting all resolved `(Oid, ObjectKind, bytes)` objects from a packfile,
/// using `external_bases` to resolve any `REF_DELTA` entries.
pub fn extract_pack_all_objects(
    pack: &[u8],
    external_bases: &HashMap<Oid, (ObjectKind, Vec<u8>)>,
) -> Result<Vec<(Oid, ObjectKind, Vec<u8>)>> {
    let (objs, _unresolved) = extract_pack_objects(pack, external_bases)?;
    Ok(objs
        .into_iter()
        .map(|(oid, (kind, data))| (oid, kind, data))
        .collect())
}

#[allow(clippy::type_complexity)]
fn extract_pack_objects(
    pack: &[u8],
    external_bases: &HashMap<Oid, (ObjectKind, Vec<u8>)>,
) -> Result<(Vec<(Oid, (ObjectKind, Vec<u8>))>, Vec<(Oid, Vec<u8>)>)> {
    if pack.len() < 32 || &pack[0..4] != PACK_MAGIC {
        return Err(GwError::Storage(
            "invalid pack in extract_pack_objects".into(),
        ));
    }
    let body_end = pack.len() - 20;
    let object_count = u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]) as u64;
    let mut pos = 12usize;

    let mut by_offset: HashMap<usize, (ObjectKind, Vec<u8>)> = HashMap::new();
    let mut local_by_oid: HashMap<Oid, (ObjectKind, Vec<u8>)> = HashMap::new();
    let mut objects = Vec::new();
    let mut unresolved = Vec::new();

    for _ in 0..object_count {
        let entry_start = pos;
        let (raw_type, expected_size) = read_entry_header(pack, &mut pos, body_end)?;
        match raw_type {
            1..=4 => {
                let kind = ObjectKind::from_u8(raw_type).unwrap();
                let data = decompress_entry(pack, &mut pos, body_end, expected_size)?;
                let oid = git_object_oid(kind, &data);
                by_offset.insert(entry_start, (kind, data.clone()));
                local_by_oid.insert(oid.clone(), (kind, data.clone()));
                objects.push((oid, (kind, data)));
            }
            6 => {
                let offset = read_ofs_delta_offset(pack, &mut pos, body_end)?;
                let base_pos = entry_start
                    .checked_sub(offset)
                    .ok_or_else(|| GwError::Storage("OFS_DELTA underflow".into()))?;
                let delta_bytes = decompress_entry(pack, &mut pos, body_end, expected_size)?;
                let (base_kind, base_data) = by_offset
                    .get(&base_pos)
                    .ok_or_else(|| GwError::Storage("OFS_DELTA base not found".into()))?;
                let reconstructed = delta::apply_git_delta(base_data, &delta_bytes)?;
                let kind = *base_kind;
                let oid = git_object_oid(kind, &reconstructed);
                by_offset.insert(entry_start, (kind, reconstructed.clone()));
                local_by_oid.insert(oid.clone(), (kind, reconstructed.clone()));
                objects.push((oid, (kind, reconstructed)));
            }
            7 => {
                if pos + 20 > body_end {
                    return Err(GwError::Storage("truncated REF_DELTA base OID".into()));
                }
                let base_oid = Oid::from_hex(hex::encode(&pack[pos..pos + 20]))?;
                pos += 20;
                let delta_bytes = decompress_entry(pack, &mut pos, body_end, expected_size)?;
                if let Some((base_kind, base_data)) = local_by_oid
                    .get(&base_oid)
                    .or_else(|| external_bases.get(&base_oid))
                {
                    let reconstructed = delta::apply_git_delta(base_data, &delta_bytes)?;
                    let kind = *base_kind;
                    let oid = git_object_oid(kind, &reconstructed);
                    by_offset.insert(entry_start, (kind, reconstructed.clone()));
                    local_by_oid.insert(oid.clone(), (kind, reconstructed.clone()));
                    objects.push((oid, (kind, reconstructed)));
                } else {
                    unresolved.push((base_oid, delta_bytes));
                }
            }
            other => {
                return Err(GwError::Storage(format!(
                    "invalid pack object type {other}"
                )));
            }
        }
    }

    Ok((objects, unresolved))
}

/// Builds a Git v2 packfile from `(ObjectKind, bytes)` pairs (useful for testing & Phase 4).
pub fn build_pack(objects: &[(ObjectKind, &[u8])]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(PACK_MAGIC);
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(objects.len() as u32).to_be_bytes());
    for (kind, data) in objects {
        write_entry_header(&mut out, *kind as u8, data.len());
        write_zlib(&mut out, data)?;
    }
    let trailer = Sha1::digest(&out);
    out.extend_from_slice(&trailer);
    Ok(out)
}

fn write_entry_header(out: &mut Vec<u8>, obj_type: u8, mut size: usize) {
    let mut byte = ((obj_type & 0x07) << 4) | ((size & 0x0f) as u8);
    size >>= 4;
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
}

fn write_zlib(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .map_err(|e| GwError::Storage(format!("zlib encode error: {e}")))?;
    let compressed = encoder
        .finish()
        .map_err(|e| GwError::Storage(format!("zlib finish error: {e}")))?;
    out.extend_from_slice(&compressed);
    Ok(())
}

fn read_entry_header(bytes: &[u8], pos: &mut usize, limit: usize) -> Result<(u8, usize)> {
    if *pos >= limit {
        return Err(GwError::Storage(
            "unexpected EOF reading pack entry header".into(),
        ));
    }
    let first = bytes[*pos];
    *pos += 1;
    let obj_type = (first >> 4) & 0x07;
    let mut size: usize = (first & 0x0f) as usize;
    let mut shift = 4usize;
    let mut cont = (first & 0x80) != 0;

    while cont {
        if *pos >= limit {
            return Err(GwError::Storage("truncated pack entry size varint".into()));
        }
        let b = bytes[*pos];
        *pos += 1;
        size |= ((b & 0x7f) as usize) << shift;
        shift += 7;
        if shift >= 64 {
            return Err(GwError::Storage("pack entry size overflow".into()));
        }
        cont = (b & 0x80) != 0;
    }

    Ok((obj_type, size))
}

fn read_ofs_delta_offset(bytes: &[u8], pos: &mut usize, limit: usize) -> Result<usize> {
    if *pos >= limit {
        return Err(GwError::Storage(
            "unexpected EOF reading OFS_DELTA offset".into(),
        ));
    }
    let mut b = bytes[*pos];
    *pos += 1;
    let mut offset: usize = (b & 0x7f) as usize;
    while (b & 0x80) != 0 {
        if *pos >= limit {
            return Err(GwError::Storage("truncated OFS_DELTA offset".into()));
        }
        b = bytes[*pos];
        *pos += 1;
        offset = ((offset + 1) << 7) | ((b & 0x7f) as usize);
    }
    Ok(offset)
}

fn decompress_entry(
    bytes: &[u8],
    pos: &mut usize,
    limit: usize,
    expected_size: usize,
) -> Result<Vec<u8>> {
    let mut decomp = Decompress::new(true);
    let mut out = vec![0u8; expected_size];
    let input = &bytes[*pos..limit];

    // Handle zero-length objects cleanly.
    if expected_size == 0 {
        let mut scratch = [0u8; 16];
        let status = decomp
            .decompress(input, &mut scratch, FlushDecompress::Finish)
            .map_err(|e| GwError::Storage(format!("zlib decompress error: {e}")))?;
        if status != Status::StreamEnd || decomp.total_out() != 0 {
            return Err(GwError::Storage(
                "zlib stream mismatch for empty object".into(),
            ));
        }
        *pos += decomp.total_in() as usize;
        return Ok(Vec::new());
    }

    let mut out_offset = 0usize;
    loop {
        let in_offset = decomp.total_in() as usize;
        let status = decomp
            .decompress(
                &input[in_offset..],
                &mut out[out_offset..],
                FlushDecompress::None,
            )
            .map_err(|e| GwError::Storage(format!("zlib decompress error: {e}")))?;
        out_offset = decomp.total_out() as usize;
        match status {
            Status::StreamEnd => break,
            Status::Ok => {
                if out_offset == expected_size {
                    // Drain final zlib trailer bytes if needed.
                    let in_off = decomp.total_in() as usize;
                    let mut extra = [0u8; 1];
                    let end_status = decomp
                        .decompress(&input[in_off..], &mut extra, FlushDecompress::Finish)
                        .map_err(|e| GwError::Storage(format!("zlib trailer error: {e}")))?;
                    if end_status == Status::StreamEnd {
                        break;
                    }
                    return Err(GwError::Storage(
                        "zlib stream exceeded expected object size".into(),
                    ));
                }
                if decomp.total_in() as usize >= input.len() {
                    return Err(GwError::Storage("truncated zlib stream in packfile".into()));
                }
            }
            Status::BufError => {
                return Err(GwError::Storage("zlib buffer error in packfile".into()));
            }
        }
    }

    if out_offset != expected_size {
        return Err(GwError::Storage(format!(
            "decompressed size mismatch: expected {expected_size}, got {out_offset}"
        )));
    }

    *pos += decomp.total_in() as usize;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_pack_validates() {
        let p = empty_pack();
        let v = validate_pack(&p).unwrap();
        assert_eq!(v.version, 2);
        assert_eq!(v.object_count, 0);
        assert_eq!(v.byte_size, 32);
    }

    #[test]
    fn corrupt_trailer_is_rejected() {
        let mut p = build_pack(&[(ObjectKind::Blob, b"hello world")]).unwrap();
        let last = p.len() - 1;
        p[last] ^= 0xff;
        assert!(validate_pack(&p).is_err());
    }

    #[test]
    fn merge_packs_deduplicates_objects() {
        let p1 = build_pack(&[
            (ObjectKind::Blob, b"shared content"),
            (ObjectKind::Blob, b"file a"),
        ])
        .unwrap();
        let p2 = build_pack(&[
            (ObjectKind::Blob, b"shared content"),
            (ObjectKind::Blob, b"file b"),
        ])
        .unwrap();

        let (merged, validated) = merge_packs(&[&p1, &p2]).unwrap();
        assert_eq!(validated.object_count, 3);
        assert_eq!(validate_pack(&merged).unwrap().pack_id, validated.pack_id);
    }
}
