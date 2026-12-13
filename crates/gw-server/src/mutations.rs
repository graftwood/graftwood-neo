//! Phase 4: Server-side mutations (`POST /commits` & `POST /merge`) producing standard
//! Git v2 `L0` packfiles directly on the server with automatic CAS retry.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gw_compactor::compact_ref_once;
use gw_core::{GwError, Oid, RefName, RefVersion, RefVersionId};
use gw_derived::merge_file_maps;
use gw_pack::{
    ObjectKind, build_pack, build_tree_hierarchy, git_object_oid, serialize_commit, validate_pack,
};
use metrics::{counter, histogram};
use serde::Deserialize;
use serde_json::json;

use crate::{AppState, normalize_repo_id, resolve_rev_oid};

const MAX_CAS_RETRIES: usize = 128;

#[derive(Debug, Deserialize)]
pub struct CommitRequest {
    #[serde(default = "default_main_ref")]
    pub ref_name: String,
    #[serde(default = "default_author")]
    pub author: String,
    #[serde(default = "default_email")]
    pub email: String,
    pub message: String,
    #[serde(default)]
    pub updates: BTreeMap<String, String>,
    #[serde(default)]
    pub deletes: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct MergeRequest {
    pub source: String,
    #[serde(default = "default_main_ref")]
    pub target: String,
    #[serde(default = "default_strategy")]
    pub strategy: String,
    #[serde(default = "default_author")]
    pub author: String,
    #[serde(default = "default_email")]
    pub email: String,
    pub message: Option<String>,
}

fn default_main_ref() -> String {
    "refs/heads/main".to_string()
}

fn default_author() -> String {
    "Graftwood Agent".to_string()
}

fn default_email() -> String {
    "agent@graftwood.local".to_string()
}

fn default_strategy() -> String {
    "merge".to_string()
}

fn normalize_ref_name(raw: &str) -> Result<RefName, String> {
    let full = if raw.starts_with("refs/") {
        raw.to_string()
    } else {
        format!("refs/heads/{raw}")
    };
    RefName::new(full).map_err(|e| e.to_string())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn trigger_post_commit(state: &Arc<AppState>, rv: &RefVersion) {
    let _ = state.derived.notify(rv);
    if state.enable_compactor {
        let meta = Arc::clone(&state.meta);
        let blobs = Arc::clone(&state.blobs);
        let policy = state.compaction_policy;
        let r_id = rv.repo_id.clone();
        let r_name = rv.ref_name.clone();
        tokio::task::spawn_blocking(move || {
            let c_start = Instant::now();
            if let Ok(created) =
                compact_ref_once(meta.as_ref(), blobs.as_ref(), &policy, &r_id, &r_name)
                && created > 0
            {
                counter!("gw_compactions_total").increment(created as u64);
                histogram!("gw_compaction_duration_ms")
                    .record(c_start.elapsed().as_secs_f64() * 1000.0);
            }
        });
    }
}

/// `POST /api/v1/repos/{repo}/commits`
///
/// Submits file updates/deletions directly via JSON without a local Git working copy.
/// Automatically retries per-ref CAS on concurrent writers by re-applying edits to the latest tip.
pub async fn agent_create_commit(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    Json(req): Json<CommitRequest>,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let ref_name = match normalize_ref_name(&req.ref_name) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };

    // Pre-compute blob objects once outside the CAS retry loop.
    let mut new_blobs: Vec<(ObjectKind, Vec<u8>)> = Vec::with_capacity(req.updates.len());
    let mut updated_oids: Vec<(String, Oid)> = Vec::with_capacity(req.updates.len());
    for (path, content) in &req.updates {
        let bytes = content.as_bytes().to_vec();
        let oid = git_object_oid(ObjectKind::Blob, &bytes);
        new_blobs.push((ObjectKind::Blob, bytes));
        updated_oids.push((path.trim_matches('/').to_string(), oid));
    }

    for attempt in 0..MAX_CAS_RETRIES {
        let latest = match state.meta.get_latest_ref(&repo_id, &ref_name) {
            Ok(v) => v,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

        let mut files = match &latest {
            Some(rv) => match state.derived_index.flatten_commit_files(&rv.tip_oid) {
                Ok(map) => map,
                Err(e) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
            },
            None => BTreeMap::new(),
        };

        for (path, oid) in &updated_oids {
            files.insert(path.clone(), oid.clone());
        }
        for del in &req.deletes {
            files.remove(del.trim_matches('/'));
        }

        let (root_tree_oid, tree_objs) = match build_tree_hierarchy(&files) {
            Ok(res) => res,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

        let parents: Vec<Oid> = latest.iter().map(|rv| rv.tip_oid.clone()).collect();
        let commit_bytes = serialize_commit(
            &root_tree_oid,
            &parents,
            &req.author,
            &req.email,
            unix_now(),
            &req.message,
        );
        let commit_oid = git_object_oid(ObjectKind::Commit, &commit_bytes);

        let mut pack_objs: Vec<(ObjectKind, &[u8])> =
            Vec::with_capacity(new_blobs.len() + tree_objs.len() + 1);
        for (k, d) in &new_blobs {
            pack_objs.push((*k, d.as_slice()));
        }
        for (k, d) in &tree_objs {
            pack_objs.push((*k, d.as_slice()));
        }
        pack_objs.push((ObjectKind::Commit, commit_bytes.as_slice()));

        let pack_bytes = match build_pack(&pack_objs) {
            Ok(p) => p,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
        let validated = match validate_pack(&pack_bytes) {
            Ok(v) => v,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

        if let Err(e) = state.blobs.put_pack(&validated.pack_id, &pack_bytes) {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
        // Index immutable objects BEFORE advancing ref CAS so concurrent readers/writers
        // never observe a committed tip_oid that is not yet in DerivedIndex.
        if let Err(e) = state.derived_index.index_pack_bytes(&pack_bytes) {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }

        let expected_prev = latest.as_ref().map(|rv| &rv.tip_oid);
        match state.meta.append_ref_version(
            &repo_id,
            &ref_name,
            expected_prev,
            commit_oid.clone(),
            validated.pack_id.clone(),
            validated.byte_size,
            validated.object_count,
            Vec::new(),
        ) {
            Ok(rv) => {
                trigger_post_commit(&state, &rv);
                histogram!("gw_server_commit_duration_ms")
                    .record(start.elapsed().as_secs_f64() * 1000.0);
                counter!("gw_server_commits_total").increment(1);
                return (
                    StatusCode::OK,
                    Json(json!({
                        "commit_oid": commit_oid.as_str(),
                        "ref_name": rv.ref_name.as_str(),
                        "seq": rv.seq,
                        "pack_id": rv.pack_id.as_str(),
                        "retries": attempt
                    })),
                )
                    .into_response();
            }
            Err(GwError::CasConflict { .. }) => {
                counter!("gw_server_cas_retries_total").increment(1);
                tokio::task::yield_now().await;
                continue;
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    (
        StatusCode::CONFLICT,
        Json(json!({ "error": "cas_retries_exhausted" })),
    )
        .into_response()
}

/// `POST /api/v1/repos/{repo}/merge`
///
/// Performs a server-side 3-way tree merge (`merge`, `squash`, or `ff`) from `source` into `target`,
/// synthesizing a valid Git v2 `L0` packfile directly on the server with structured conflict errors.
pub async fn agent_merge(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    Json(req): Json<MergeRequest>,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let target_ref = match normalize_ref_name(&req.target) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };

    let source_oid = match resolve_rev_oid(&state, &repo_id, &req.source) {
        Ok(oid) => oid,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };

    // Capture source ref causal dependency if `source` is a branch ref.
    let source_dep = normalize_ref_name(&req.source)
        .ok()
        .and_then(|src_ref| state.meta.get_latest_ref(&repo_id, &src_ref).ok().flatten())
        .map(|rv| RefVersionId {
            ref_name: rv.ref_name,
            seq: rv.seq,
        });

    let source_files = match state.derived_index.flatten_commit_files(&source_oid) {
        Ok(m) => m,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    for attempt in 0..MAX_CAS_RETRIES {
        let target_rv = match state.meta.get_latest_ref(&repo_id, &target_ref) {
            Ok(Some(rv)) => rv,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    format!("target ref not found: {target_ref}"),
                )
                    .into_response();
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

        let target_oid = target_rv.tip_oid.clone();
        if target_oid == source_oid {
            return (
                StatusCode::OK,
                Json(json!({
                    "status": "already_up_to_date",
                    "commit_oid": target_oid.as_str(),
                    "ref_name": target_ref.as_str(),
                    "seq": target_rv.seq
                })),
            )
                .into_response();
        }

        let base_oid = state.derived_index.merge_base(&target_oid, &source_oid);
        let base_files = match &base_oid {
            Some(b) => state
                .derived_index
                .flatten_commit_files(b)
                .unwrap_or_default(),
            None => BTreeMap::new(),
        };
        let target_files = match state.derived_index.flatten_commit_files(&target_oid) {
            Ok(m) => m,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

        let merged_files = match merge_file_maps(&base_files, &target_files, &source_files) {
            Ok(m) => m,
            Err(conflicts) => {
                counter!("gw_server_merge_conflicts_total").increment(1);
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "merge_conflict",
                        "conflicts": conflicts
                    })),
                )
                    .into_response();
            }
        };

        let (root_tree_oid, tree_objs) = match build_tree_hierarchy(&merged_files) {
            Ok(res) => res,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

        // Include any blobs from `merged_files` that are new relative to `target_files` so
        // the synthesized `L0` packfile is completely self-contained for `target` fetchers.
        let mut extra_blobs: Vec<(ObjectKind, Vec<u8>)> = Vec::new();
        for (path, oid) in &merged_files {
            if target_files.get(path) != Some(oid)
                && let Some((kind, data)) = state.derived_index.get_object(oid)
            {
                extra_blobs.push((kind, data));
            }
        }

        let parents = match req.strategy.as_str() {
            "squash" => vec![target_oid.clone()],
            _ => vec![target_oid.clone(), source_oid.clone()],
        };
        let msg = req
            .message
            .clone()
            .unwrap_or_else(|| format!("Merge {} into {}", req.source, target_ref));

        let commit_bytes = serialize_commit(
            &root_tree_oid,
            &parents,
            &req.author,
            &req.email,
            unix_now(),
            &msg,
        );
        let commit_oid = git_object_oid(ObjectKind::Commit, &commit_bytes);

        let mut pack_objs: Vec<(ObjectKind, &[u8])> =
            Vec::with_capacity(extra_blobs.len() + tree_objs.len() + 1);
        for (k, d) in &extra_blobs {
            pack_objs.push((*k, d.as_slice()));
        }
        for (k, d) in &tree_objs {
            pack_objs.push((*k, d.as_slice()));
        }
        pack_objs.push((ObjectKind::Commit, commit_bytes.as_slice()));

        let pack_bytes = match build_pack(&pack_objs) {
            Ok(p) => p,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
        let validated = match validate_pack(&pack_bytes) {
            Ok(v) => v,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };

        if let Err(e) = state.blobs.put_pack(&validated.pack_id, &pack_bytes) {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
        if let Err(e) = state.derived_index.index_pack_bytes(&pack_bytes) {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }

        let mut deps = Vec::new();
        if req.strategy != "squash"
            && let Some(ref sd) = source_dep
            && sd.ref_name != target_ref
        {
            deps.push(sd.clone());
        }

        match state.meta.append_ref_version(
            &repo_id,
            &target_ref,
            Some(&target_oid),
            commit_oid.clone(),
            validated.pack_id.clone(),
            validated.byte_size,
            validated.object_count,
            deps,
        ) {
            Ok(rv) => {
                trigger_post_commit(&state, &rv);
                histogram!("gw_server_merge_duration_ms")
                    .record(start.elapsed().as_secs_f64() * 1000.0);
                counter!("gw_server_merges_total").increment(1);
                return (
                    StatusCode::OK,
                    Json(json!({
                        "status": "merged",
                        "commit_oid": commit_oid.as_str(),
                        "ref_name": rv.ref_name.as_str(),
                        "seq": rv.seq,
                        "pack_id": rv.pack_id.as_str(),
                        "retries": attempt
                    })),
                )
                    .into_response();
            }
            Err(GwError::CasConflict { .. }) => {
                counter!("gw_server_cas_retries_total").increment(1);
                tokio::task::yield_now().await;
                continue;
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    (
        StatusCode::CONFLICT,
        Json(json!({ "error": "cas_retries_exhausted" })),
    )
        .into_response()
}
