//! Git Protocol v2 (`ls-refs`, `fetch` with `packfile-uri`) and `git-receive-pack` handlers.
//!
//! Combines Pando's `packfile-uri` static cover delivery + trunk-only base advertisement
//! with Scion's scoped `ls-refs` prefix filtering.

pub mod pktline;

use std::collections::{HashMap, HashSet};

use gw_core::{
    BlobStore, FetchPlan, GwError, MetaStore, Oid, PackId, RefName, RefVersion, RefVersionId,
    RepoId, Result, VersionSeq, plan_covers,
};
use gw_pack::{
    ObjectKind, build_pack, empty_pack, extract_pack_all_objects, merge_packs, resolve_thin_packs,
    validate_pack,
};

use crate::pktline::{PktLine, read_pkt, write_delim, write_flush, write_pkt, write_sideband};

const ZERO_OID: &str = "0000000000000000000000000000000000000000";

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

/// Configuration for Git Smart HTTP handlers.
#[derive(Debug, Clone)]
pub struct GitConfig {
    /// Base URL for `packfile-uri` responses (e.g., `"http://127.0.0.1:8080"`).
    pub cache_base_url: String,
    /// Designated trunk branch used for Pando's trunk-only base advertisement.
    pub trunk_ref: String,
    /// When true, `receive-pack` advertises only the trunk branch (Pando mode).
    pub trunk_only_advertisement: bool,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            cache_base_url: "http://127.0.0.1:8080".to_string(),
            trunk_ref: "refs/heads/main".to_string(),
            trunk_only_advertisement: false,
        }
    }
}

/// Summary returned after processing a `git-receive-pack` push (useful for metrics & compactor).
#[derive(Debug, Clone)]
pub struct PushOutcome {
    pub response_body: Vec<u8>,
    pub committed_versions: Vec<RefVersion>,
    pub cas_conflicts: usize,
    pub pack_bytes: u64,
    pub pack_objects: u64,
}

/// Summary returned after processing a `git-upload-pack` request (useful for metrics).
#[derive(Debug, Clone)]
pub struct UploadPackOutcome {
    pub response_body: Vec<u8>,
    pub command: String,
    pub planned_pack_count: usize,
    pub used_packfile_uri: bool,
}

/// Handles `GET /<repo>.git/info/refs?service=git-upload-pack` (Git Protocol v2).
pub fn upload_pack_info_refs_v2() -> Vec<u8> {
    let mut out = Vec::new();
    write_pkt(&mut out, b"# service=git-upload-pack\n");
    write_flush(&mut out);
    write_pkt(&mut out, b"version 2\n");
    write_pkt(&mut out, b"agent=graftwood-neo/0.1\n");
    write_pkt(&mut out, b"ls-refs=unborn\n");
    write_pkt(&mut out, b"fetch=packfile-uris filter\n");
    write_pkt(&mut out, b"object-format=sha1\n");
    write_flush(&mut out);
    out
}

/// Handles `GET /<repo>.git/info/refs?service=git-receive-pack`.
pub fn receive_pack_info_refs(
    meta: &dyn MetaStore,
    repo_id: &RepoId,
    config: &GitConfig,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    write_pkt(&mut out, b"# service=git-receive-pack\n");
    write_flush(&mut out);

    let refs = if config.trunk_only_advertisement {
        let trunk = RefName::new(&config.trunk_ref)?;
        meta.get_latest_ref(repo_id, &trunk)?
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        meta.list_refs_with_prefix(repo_id, "refs/")?
    };

    let caps =
        "report-status delete-refs side-band-64k quiet atomic ofs-delta agent=graftwood-neo/0.1";
    if refs.is_empty() {
        let line = format!("{ZERO_OID} capabilities^{{}}\0{caps}\n");
        write_pkt(&mut out, line.as_bytes());
    } else {
        for (i, rv) in refs.iter().enumerate() {
            let line = if i == 0 {
                format!("{} {}\0{caps}\n", rv.tip_oid, rv.ref_name)
            } else {
                format!("{} {}\n", rv.tip_oid, rv.ref_name)
            };
            write_pkt(&mut out, line.as_bytes());
        }
    }
    write_flush(&mut out);
    Ok(out)
}

/// Optional lookup callback for serving on-demand promisor objects (e.g., from `DerivedIndex`).
pub type ObjectLookup<'a> = &'a dyn Fn(&Oid) -> Option<(ObjectKind, Vec<u8>)>;

/// Handles `POST /<repo>.git/git-upload-pack` (Git Protocol v2: `ls-refs` & `fetch`).
pub fn handle_upload_pack_v2(
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    repo_id: &RepoId,
    config: &GitConfig,
    body: &[u8],
) -> Result<UploadPackOutcome> {
    handle_upload_pack_v2_with_lookup(meta, blobs, repo_id, config, body, None)
}

/// Handles `POST /<repo>.git/git-upload-pack` with an optional derived object lookup for
/// partial-clone (`--filter=blob:none`) on-demand promisor object fetches.
pub fn handle_upload_pack_v2_with_lookup(
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    repo_id: &RepoId,
    config: &GitConfig,
    body: &[u8],
    object_lookup: Option<ObjectLookup<'_>>,
) -> Result<UploadPackOutcome> {
    let mut pos = 0usize;
    let mut command = String::new();
    let mut args = Vec::new();
    let mut in_args = false;

    while let Some(pkt) = read_pkt(body, &mut pos)? {
        match pkt {
            PktLine::Delim => in_args = true,
            PktLine::Flush => break,
            PktLine::ResponseEnd => break,
            PktLine::Data(raw) => {
                let line = std::str::from_utf8(raw)
                    .map_err(|_| GwError::Storage("non-UTF8 upload-pack pkt-line".into()))?
                    .trim_end_matches('\n');
                if !in_args {
                    if let Some(cmd) = line.strip_prefix("command=") {
                        command = cmd.to_string();
                    }
                } else {
                    args.push(line.to_string());
                }
            }
        }
    }

    match command.as_str() {
        "ls-refs" => {
            let resp = handle_ls_refs(meta, repo_id, config, &args)?;
            Ok(UploadPackOutcome {
                response_body: resp,
                command,
                planned_pack_count: 0,
                used_packfile_uri: false,
            })
        }
        "fetch" => handle_fetch(meta, blobs, repo_id, config, &args, object_lookup),
        other => Err(GwError::Storage(format!(
            "unsupported git protocol v2 command: {other}"
        ))),
    }
}

fn handle_ls_refs(
    meta: &dyn MetaStore,
    repo_id: &RepoId,
    config: &GitConfig,
    args: &[String],
) -> Result<Vec<u8>> {
    let mut prefixes = Vec::new();
    let mut want_symrefs = false;
    let mut want_unborn = false;

    for arg in args {
        if arg == "symrefs" {
            want_symrefs = true;
        } else if arg == "unborn" {
            want_unborn = true;
        } else if let Some(p) = arg.strip_prefix("ref-prefix ") {
            prefixes.push(p.to_string());
        }
    }

    let mut out = Vec::new();
    let include_head = prefixes.is_empty() || prefixes.iter().any(|p| "HEAD".starts_with(p));

    // Resolve HEAD -> trunk_ref (or master if trunk_ref doesn't exist yet).
    if include_head {
        let trunk = RefName::new(&config.trunk_ref)?;
        let head_target = if let Some(rv) = meta.get_latest_ref(repo_id, &trunk)? {
            Some((trunk.as_str().to_string(), rv))
        } else {
            let master = RefName::new("refs/heads/master")?;
            meta.get_latest_ref(repo_id, &master)?
                .map(|rv| (master.as_str().to_string(), rv))
        };

        if let Some((target_name, rv)) = head_target {
            let line = if want_symrefs {
                format!("{} HEAD symref-target:{target_name}\n", rv.tip_oid)
            } else {
                format!("{} HEAD\n", rv.tip_oid)
            };
            write_pkt(&mut out, line.as_bytes());
        } else if want_unborn {
            let line = if want_symrefs {
                format!("unborn HEAD symref-target:{}\n", config.trunk_ref)
            } else {
                "unborn HEAD\n".to_string()
            };
            write_pkt(&mut out, line.as_bytes());
        }
    }

    let mut emitted = HashSet::new();
    let query_prefixes: Vec<&str> = if prefixes.is_empty() {
        vec!["refs/"]
    } else {
        prefixes
            .iter()
            .filter(|p| *p != "HEAD")
            .map(|s| s.as_str())
            .collect()
    };

    for prefix in query_prefixes {
        for rv in meta.list_refs_with_prefix(repo_id, prefix)? {
            if emitted.insert(rv.ref_name.clone()) {
                let line = format!("{} {}\n", rv.tip_oid, rv.ref_name);
                write_pkt(&mut out, line.as_bytes());
            }
        }
    }

    write_flush(&mut out);
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectFilter {
    None,
    BlobNone,
    TreeZero,
}

fn handle_fetch(
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    repo_id: &RepoId,
    config: &GitConfig,
    args: &[String],
    object_lookup: Option<ObjectLookup<'_>>,
) -> Result<UploadPackOutcome> {
    let mut wants: Vec<Oid> = Vec::new();
    let mut haves: HashSet<Oid> = HashSet::new();
    let mut has_done = false;
    let mut supports_packfile_uri = false;
    let mut filter = ObjectFilter::None;

    for arg in args {
        if let Some(w) = arg.strip_prefix("want ") {
            wants.push(Oid::from_hex(w.trim())?);
        } else if let Some(h) = arg.strip_prefix("have ") {
            haves.insert(Oid::from_hex(h.trim())?);
        } else if arg == "done" {
            has_done = true;
        } else if let Some(f) = arg.strip_prefix("filter ") {
            match f.trim() {
                "blob:none" => filter = ObjectFilter::BlobNone,
                "tree:0" => filter = ObjectFilter::TreeZero,
                _ => {}
            }
        } else if let Some(protos) = arg.strip_prefix("packfile-uris ")
            && protos
                .split(',')
                .any(|p| p.trim() == "http" || p.trim() == "https")
        {
            supports_packfile_uri = true;
        }
    }

    // Build lookup of known refs and find which `have` OIDs match known versions.
    let all_refs = meta.list_refs_with_prefix(repo_id, "refs/")?;
    let mut have_seq_by_ref: HashMap<RefName, VersionSeq> = HashMap::new();
    let mut matched_haves: Vec<Oid> = Vec::new();

    for rv in &all_refs {
        for h in &haves {
            if let Some(found) = meta.find_version_by_tip_oid(repo_id, &rv.ref_name, h)? {
                let entry = have_seq_by_ref.entry(rv.ref_name.clone()).or_insert(0);
                if found.seq > *entry {
                    *entry = found.seq;
                }
                if !matched_haves.contains(h) {
                    matched_haves.push(h.clone());
                }
            }
        }
    }

    // If client did not send `done` and we found no matching haves, reply NAK so client
    // sends another negotiation round (or `done`).
    if !has_done && !haves.is_empty() && matched_haves.is_empty() {
        let mut out = Vec::new();
        write_pkt(&mut out, b"acknowledgments\n");
        write_pkt(&mut out, b"NAK\n");
        write_flush(&mut out);
        return Ok(UploadPackOutcome {
            response_body: out,
            command: "fetch".into(),
            planned_pack_count: 0,
            used_packfile_uri: false,
        });
    }

    // Collect target (RefName, want_seq) pairs for all wanted OIDs + their causal dependencies.
    let mut required_ranges: HashMap<RefName, VersionSeq> = HashMap::new();
    let mut dep_queue: Vec<RefVersionId> = Vec::new();

    for want_oid in &wants {
        for rv in &all_refs {
            if let Some(found) = meta.find_version_by_tip_oid(repo_id, &rv.ref_name, want_oid)? {
                let entry = required_ranges.entry(rv.ref_name.clone()).or_insert(0);
                if found.seq > *entry {
                    *entry = found.seq;
                }
                // Walk all versions in (have_seq, found.seq] to collect causal_deps.
                let start = have_seq_by_ref.get(&rv.ref_name).copied().unwrap_or(0) + 1;
                for seq in start..=found.seq {
                    if let Some(v) = meta.get_ref_version(repo_id, &rv.ref_name, seq)? {
                        dep_queue.extend(v.causal_deps);
                    }
                }
            }
        }
    }

    // Expand transitive causal dependencies (e.g., feature branch -> trunk@seq).
    let mut visited_deps = HashSet::new();
    while let Some(dep) = dep_queue.pop() {
        if !visited_deps.insert(dep.clone()) {
            continue;
        }
        let entry = required_ranges.entry(dep.ref_name.clone()).or_insert(0);
        if dep.seq > *entry {
            *entry = dep.seq;
        }
        if let Some(v) = meta.get_ref_version(repo_id, &dep.ref_name, dep.seq)? {
            dep_queue.extend(v.causal_deps);
        }
    }

    // Plan covers for each required ref range, ordering trunk first so bases precede deltas.
    let mut ordered_refs: Vec<(RefName, VersionSeq)> = required_ranges.into_iter().collect();
    ordered_refs.sort_by(|(a, _), (b, _)| {
        let a_is_trunk = a.as_str() == config.trunk_ref;
        let b_is_trunk = b.as_str() == config.trunk_ref;
        b_is_trunk.cmp(&a_is_trunk).then_with(|| a.cmp(b))
    });

    let mut planned_packs: Vec<PackId> = Vec::new();
    let mut seen_packs: HashSet<PackId> = HashSet::new();

    for (ref_name, want_seq) in ordered_refs {
        let have_seq = have_seq_by_ref.get(&ref_name).copied().unwrap_or(0);
        if want_seq <= have_seq {
            continue;
        }
        let covers = meta.list_covers_in_range(repo_id, &ref_name, have_seq, want_seq)?;
        let plan = plan_covers(have_seq, want_seq, &covers)?;
        for pack_id in plan.packs {
            if seen_packs.insert(pack_id.clone()) {
                planned_packs.push(pack_id);
            }
        }
    }

    let mut out = Vec::new();

    // If client didn't send `done` but we matched haves, send acknowledgments + ready.
    if !has_done && !matched_haves.is_empty() {
        write_pkt(&mut out, b"acknowledgments\n");
        for h in &matched_haves {
            write_pkt(&mut out, format!("ACK {h}\n").as_bytes());
        }
        write_pkt(&mut out, b"ready\n");
        write_delim(&mut out);
    }

    // Handle on-demand promisor object fetches (e.g., lazy blob download in `--filter=blob:none`).
    if planned_packs.is_empty()
        && !wants.is_empty()
        && let Some(lookup) = object_lookup
    {
        let mut found_objs: Vec<(ObjectKind, Vec<u8>)> = Vec::new();
        for w in &wants {
            if let Some(obj) = lookup(w) {
                found_objs.push(obj);
            }
        }
        let pack_bytes = if found_objs.is_empty() {
            empty_pack()
        } else {
            let refs: Vec<(ObjectKind, &[u8])> =
                found_objs.iter().map(|(k, d)| (*k, d.as_slice())).collect();
            build_pack(&refs)?
        };
        write_pkt(&mut out, b"packfile\n");
        write_sideband(&mut out, 1, &pack_bytes);
        write_flush(&mut out);
        return Ok(UploadPackOutcome {
            response_body: out,
            command: "fetch".into(),
            planned_pack_count: 1,
            used_packfile_uri: false,
        });
    }

    let planned_pack_count = planned_packs.len();

    // Handle Git partial-clone object filters (`--filter=blob:none`, `--filter=tree:0`).
    if filter != ObjectFilter::None && !planned_packs.is_empty() {
        let mut all_objs: HashMap<Oid, (ObjectKind, Vec<u8>)> = HashMap::new();
        let mut order: Vec<Oid> = Vec::new();
        for pack_id in &planned_packs {
            let bytes = blobs.get_pack(pack_id)?;
            let extracted = extract_pack_all_objects(&bytes, &all_objs)?;
            for (oid, kind, data) in extracted {
                if !all_objs.contains_key(&oid) {
                    all_objs.insert(oid.clone(), (kind, data));
                    order.push(oid);
                }
            }
        }
        let filtered: Vec<(ObjectKind, &[u8])> = order
            .iter()
            .filter_map(|oid| {
                let (kind, data) = &all_objs[oid];
                let keep = match filter {
                    ObjectFilter::None => true,
                    ObjectFilter::BlobNone => *kind != ObjectKind::Blob,
                    ObjectFilter::TreeZero => {
                        *kind != ObjectKind::Blob && *kind != ObjectKind::Tree
                    }
                };
                keep.then_some((*kind, data.as_slice()))
            })
            .collect();
        let pack_bytes = if filtered.is_empty() {
            empty_pack()
        } else {
            build_pack(&filtered)?
        };
        write_pkt(&mut out, b"packfile\n");
        write_sideband(&mut out, 1, &pack_bytes);
        write_flush(&mut out);
        return Ok(UploadPackOutcome {
            response_body: out,
            command: "fetch".into(),
            planned_pack_count,
            used_packfile_uri: false,
        });
    }

    if supports_packfile_uri && !planned_packs.is_empty() {
        let base = config.cache_base_url.trim_end_matches('/');
        let mut uri_entries: Vec<(String, PackId)> = Vec::new();
        let mut uri_raw_packs: Vec<Vec<u8>> = Vec::new();
        let mut thin_inline_packs: Vec<Vec<u8>> = Vec::new();

        // Git's `packfile-uris` protocol requires offloaded packs to be self-contained (non-thin)
        // because `index-pack --fix-thin` mutates thin packs and changes their trailing SHA-1 hash.
        // Self-contained L0s and compacted covers go via `packfile-uri`; thin L0 deltas go inline
        // (with any deltas referencing `uri_raw_packs` resolved so fresh clones succeed).
        for pack_id in &planned_packs {
            let pack_bytes = blobs.get_pack(pack_id)?;
            let validated = validate_pack(&pack_bytes)?;
            if validated.ref_delta_bases.is_empty() {
                let pack_sha1 = hex::encode(&pack_bytes[pack_bytes.len() - 20..]);
                uri_entries.push((pack_sha1, pack_id.clone()));
                uri_raw_packs.push(pack_bytes);
            } else {
                thin_inline_packs.push(pack_bytes);
            }
        }

        let used_uri = !uri_entries.is_empty();
        if used_uri {
            write_pkt(&mut out, b"packfile-uris\n");
            for (pack_sha1, pack_id) in &uri_entries {
                let line = format!("{pack_sha1} {base}/packs/{pack_id}\n");
                write_pkt(&mut out, line.as_bytes());
            }
            write_delim(&mut out);
        }

        let inline_bytes = if thin_inline_packs.is_empty() {
            empty_pack()
        } else if !uri_raw_packs.is_empty() {
            let base_slices: Vec<&[u8]> = uri_raw_packs.iter().map(|v| v.as_slice()).collect();
            let thin_slices: Vec<&[u8]> = thin_inline_packs.iter().map(|v| v.as_slice()).collect();
            resolve_thin_packs(&base_slices, &thin_slices)?
        } else if thin_inline_packs.len() == 1 {
            thin_inline_packs.into_iter().next().unwrap()
        } else {
            let slices: Vec<&[u8]> = thin_inline_packs.iter().map(|v| v.as_slice()).collect();
            let (merged, _) = merge_packs(&slices)?;
            merged
        };

        write_pkt(&mut out, b"packfile\n");
        write_sideband(&mut out, 1, &inline_bytes);
        write_flush(&mut out);

        return Ok(UploadPackOutcome {
            response_body: out,
            command: "fetch".into(),
            planned_pack_count,
            used_packfile_uri: used_uri,
        });
    }

    // Fallback for clients without `packfile-uri`: merge planned packs and stream inline.
    let inline_pack = if planned_packs.is_empty() {
        empty_pack()
    } else if planned_packs.len() == 1 {
        blobs.get_pack(&planned_packs[0])?
    } else {
        let raw_packs: Vec<Vec<u8>> = planned_packs
            .iter()
            .map(|id| blobs.get_pack(id))
            .collect::<Result<Vec<_>>>()?;
        let slices: Vec<&[u8]> = raw_packs.iter().map(|v| v.as_slice()).collect();
        let (merged, _) = merge_packs(&slices)?;
        merged
    };

    write_pkt(&mut out, b"packfile\n");
    write_sideband(&mut out, 1, &inline_pack);
    write_flush(&mut out);

    Ok(UploadPackOutcome {
        response_body: out,
        command: "fetch".into(),
        planned_pack_count,
        used_packfile_uri: false,
    })
}

/// Handles `POST /<repo>.git/git-receive-pack` (streaming L0 packfile validation + per-ref CAS).
pub fn handle_receive_pack(
    meta: &dyn MetaStore,
    blobs: &dyn BlobStore,
    repo_id: &RepoId,
    config: &GitConfig,
    body: &[u8],
) -> Result<PushOutcome> {
    let mut pos = 0usize;
    let mut commands: Vec<(Option<Oid>, Oid, RefName)> = Vec::new();
    let mut use_sideband = false;

    while let Some(pkt) = read_pkt(body, &mut pos)? {
        match pkt {
            PktLine::Flush => break,
            PktLine::Data(raw) => {
                let (cmd_bytes, caps_bytes) = match raw.iter().position(|&b| b == 0) {
                    Some(idx) => (&raw[..idx], Some(&raw[idx + 1..])),
                    None => (raw, None),
                };
                if let Some(caps) = caps_bytes {
                    let caps_str = String::from_utf8_lossy(caps);
                    if caps_str.contains("side-band-64k") {
                        use_sideband = true;
                    }
                }
                let cmd_str = std::str::from_utf8(cmd_bytes)
                    .map_err(|_| GwError::Storage("non-UTF8 receive-pack command".into()))?
                    .trim();
                let parts: Vec<&str> = cmd_str.split_whitespace().collect();
                if parts.len() != 3 {
                    return Err(GwError::Storage(format!(
                        "malformed receive-pack command: {cmd_str}"
                    )));
                }
                let old_oid = if parts[0] == ZERO_OID {
                    None
                } else {
                    Some(Oid::from_hex(parts[0])?)
                };
                let new_oid = Oid::from_hex(parts[1])?;
                let ref_name = RefName::new(parts[2])?;
                commands.push((old_oid, new_oid, ref_name));
            }
            _ => {}
        }
    }

    let pack_bytes = &body[pos..];
    let validated = if pack_bytes.is_empty() {
        let ep = empty_pack();
        let v = validate_pack(&ep)?;
        blobs.put_pack(&v.pack_id, &ep)?;
        v
    } else {
        let v = validate_pack(pack_bytes)?;
        // Causal closure invariant: persist immutable L0 packfile BEFORE committing metadata.
        blobs.put_pack(&v.pack_id, pack_bytes)?;
        v
    };

    // Determine causal dependency on trunk if pushing a non-trunk ref.
    let trunk_ref = RefName::new(&config.trunk_ref)?;
    let trunk_dep = meta
        .get_latest_ref(repo_id, &trunk_ref)?
        .map(|rv| RefVersionId {
            ref_name: trunk_ref.clone(),
            seq: rv.seq,
        });

    let mut status_buf = Vec::new();
    write_pkt(&mut status_buf, b"unpack ok\n");

    let mut committed_versions = Vec::new();
    let mut cas_conflicts = 0usize;

    for (old_oid, new_oid, ref_name) in commands {
        let mut deps = Vec::new();
        if ref_name != trunk_ref
            && let Some(ref td) = trunk_dep
        {
            deps.push(td.clone());
        }

        match meta.append_ref_version(
            repo_id,
            &ref_name,
            old_oid.as_ref(),
            new_oid,
            validated.pack_id.clone(),
            validated.byte_size,
            validated.object_count,
            deps,
        ) {
            Ok(rv) => {
                committed_versions.push(rv);
                write_pkt(&mut status_buf, format!("ok {ref_name}\n").as_bytes());
            }
            Err(GwError::CasConflict { .. }) => {
                cas_conflicts += 1;
                write_pkt(
                    &mut status_buf,
                    format!("ng {ref_name} non-fast-forward (CAS conflict)\n").as_bytes(),
                );
            }
            Err(e) => {
                write_pkt(&mut status_buf, format!("ng {ref_name} {e}\n").as_bytes());
            }
        }
    }
    write_flush(&mut status_buf);

    let response_body = if use_sideband {
        let mut framed = Vec::new();
        write_sideband(&mut framed, 1, &status_buf);
        write_flush(&mut framed);
        framed
    } else {
        status_buf
    };

    Ok(PushOutcome {
        response_body,
        committed_versions,
        cas_conflicts,
        pack_bytes: validated.byte_size,
        pack_objects: validated.object_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_pack_info_refs_advertises_v2_and_packfile_uris() {
        let bytes = upload_pack_info_refs_v2();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("version 2"));
        assert!(text.contains("ls-refs=unborn"));
        assert!(text.contains("fetch=packfile-uris"));
    }
}
