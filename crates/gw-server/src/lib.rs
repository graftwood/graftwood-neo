//! Graftwood Neo HTTP/Git Protocol v2 server library.

pub mod mutations;
pub mod sync;

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use flate2::read::GzDecoder;
use gw_cache::{CacheError, CachePolicy, ExpressCache};
use gw_compactor::{CompactionPolicy, compact_ref_once};
use gw_core::{BlobStore, MetaStore, Oid, PackId, RefName, RepoId};
use gw_derived::{DerivedIndex, DerivedRegistry};
use gw_git::{
    GitConfig, handle_receive_pack, handle_upload_pack_v2_with_lookup, receive_pack_info_refs,
    upload_pack_info_refs_v2,
};
use gw_sync::SyncRegistry;
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::PrometheusHandle;
use serde_json::json;

pub struct AppState {
    pub meta: Arc<dyn MetaStore>,
    pub blobs: Arc<dyn BlobStore>,
    pub pack_cache: Arc<ExpressCache>,
    pub git_config: GitConfig,
    pub compaction_policy: CompactionPolicy,
    pub enable_compactor: bool,
    pub derived: Arc<DerivedRegistry>,
    pub derived_index: Arc<DerivedIndex>,
    pub sync_registry: Arc<SyncRegistry>,
    pub metrics_handle: Option<PrometheusHandle>,
}

impl AppState {
    pub fn with_default_cache(
        meta: Arc<dyn MetaStore>,
        blobs: Arc<dyn BlobStore>,
        git_config: GitConfig,
        compaction_policy: CompactionPolicy,
        enable_compactor: bool,
        mut derived: DerivedRegistry,
        metrics_handle: Option<PrometheusHandle>,
    ) -> Self {
        let pack_cache = Arc::new(ExpressCache::new(
            Arc::clone(&blobs),
            CachePolicy::default(),
        ));
        let derived_index = Arc::new(DerivedIndex::new(Arc::clone(&blobs)));
        derived.register(Arc::clone(&derived_index) as Arc<dyn gw_core::DerivedWorker>);
        Self {
            meta,
            blobs,
            pack_cache,
            git_config,
            compaction_policy,
            enable_compactor,
            derived: Arc::new(derived),
            derived_index,
            sync_registry: Arc::new(SyncRegistry::new()),
            metrics_handle,
        }
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics_handler))
        .route("/packs/{pack_id}", get(serve_pack))
        // Scion-inspired Zero-Checkout Read-Only Agent APIs
        .route("/api/v1/repos/{repo}/tree/{rev}", get(agent_tree_root))
        .route(
            "/api/v1/repos/{repo}/tree/{rev}/{*path}",
            get(agent_tree_path),
        )
        .route("/api/v1/repos/{repo}/blob/{rev}/{*path}", get(agent_blob))
        .route("/api/v1/repos/{repo}/diff/{base}/{head}", get(agent_diff))
        .route(
            "/api/v1/repos/{repo}/merge-base/{a}/{b}",
            get(agent_merge_base),
        )
        // Phase 4: Server-side mutations & agent merge queue
        .route(
            "/api/v1/repos/{repo}/commits",
            post(mutations::agent_create_commit),
        )
        .route("/api/v1/repos/{repo}/merge", post(mutations::agent_merge))
        // Phase 6: Upstream GitHub / Git repository sync & webhooks
        .route(
            "/api/v1/repos/{repo}/upstream",
            post(sync::register_upstream),
        )
        .route("/api/v1/repos/{repo}/sync/pull", post(sync::trigger_pull))
        .route("/api/v1/repos/{repo}/sync/push", post(sync::trigger_push))
        .route("/webhooks/github/{repo}", post(sync::github_webhook))
        // Git Smart HTTP Protocol v2 & receive-pack
        .route("/{repo}/info/refs", get(info_refs))
        .route("/{repo}/git-upload-pack", post(upload_pack))
        .route("/{repo}/git-receive-pack", post(receive_pack))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok\n"
}

async fn metrics_handler(State(state): State<Arc<AppState>>) -> Response {
    match &state.metrics_handle {
        Some(handle) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            )],
            handle.render(),
        )
            .into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics exporter not enabled\n",
        )
            .into_response(),
    }
}

pub(crate) fn normalize_repo_id(raw: &str) -> RepoId {
    RepoId::new(raw.strip_suffix(".git").unwrap_or(raw))
}

/// Transparently gunzips HTTP request bodies when Git sends `Content-Encoding: gzip`.
fn decode_request_body(headers: &HeaderMap, body: Bytes) -> Result<Vec<u8>, String> {
    let is_gzip = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));

    if is_gzip {
        let mut decoder = GzDecoder::new(body.as_ref());
        let mut decoded = Vec::new();
        decoder
            .read_to_end(&mut decoded)
            .map_err(|e| format!("gzip decode failed: {e}"))?;
        Ok(decoded)
    } else {
        Ok(body.to_vec())
    }
}

async fn info_refs(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let repo_id = normalize_repo_id(&repo);
    match params.get("service").map(|s| s.as_str()) {
        Some("git-upload-pack") => {
            let body = upload_pack_info_refs_v2();
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/x-git-upload-pack-advertisement"),
                )],
                body,
            )
                .into_response()
        }
        Some("git-receive-pack") => {
            match receive_pack_info_refs(state.meta.as_ref(), &repo_id, &state.git_config) {
                Ok(body) => (
                    StatusCode::OK,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/x-git-receive-pack-advertisement"),
                    )],
                    body,
                )
                    .into_response(),
                Err(e) => {
                    eprintln!("[gw-server] upload_pack error: {e}");
                    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
                }
            }
        }
        _ => (
            StatusCode::BAD_REQUEST,
            "missing or unsupported service parameter\n",
        )
            .into_response(),
    }
}

async fn upload_pack(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let body = match decode_request_body(&headers, body) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };

    let lookup = |oid: &Oid| state.derived_index.get_object(oid);
    match handle_upload_pack_v2_with_lookup(
        state.meta.as_ref(),
        state.blobs.as_ref(),
        &repo_id,
        &state.git_config,
        &body,
        Some(&lookup),
    ) {
        Ok(outcome) => {
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            if outcome.command == "fetch" {
                histogram!("gw_fetch_plan_duration_ms").record(elapsed_ms);
                counter!("gw_fetches_total", "packfile_uri" => outcome.used_packfile_uri.to_string())
                    .increment(1);
                gauge!("gw_fetch_plan_pack_count").set(outcome.planned_pack_count as f64);
            }
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/x-git-upload-pack-result"),
                )],
                outcome.response_body,
            )
                .into_response()
        }
        Err(e) => {
            eprintln!("[gw-server] upload_pack error: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

async fn receive_pack(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let body = match decode_request_body(&headers, body) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };

    match handle_receive_pack(
        state.meta.as_ref(),
        state.blobs.as_ref(),
        &repo_id,
        &state.git_config,
        &body,
    ) {
        Ok(outcome) => {
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            histogram!("gw_push_duration_ms").record(elapsed_ms);
            counter!("gw_pack_bytes_in_total").increment(outcome.pack_bytes);
            if outcome.cas_conflicts > 0 {
                counter!("gw_cas_conflicts_total").increment(outcome.cas_conflicts as u64);
            }
            counter!("gw_pushes_total", "status" => "ok").increment(1);

            // Notify derived workers & trigger background compaction off the critical path.
            for rv in &outcome.committed_versions {
                let _ = state.derived.notify(rv);
            }
            if state.enable_compactor && !outcome.committed_versions.is_empty() {
                let meta = Arc::clone(&state.meta);
                let blobs = Arc::clone(&state.blobs);
                let policy = state.compaction_policy;
                let refs: Vec<_> = outcome
                    .committed_versions
                    .iter()
                    .map(|rv| (rv.repo_id.clone(), rv.ref_name.clone()))
                    .collect();
                tokio::task::spawn_blocking(move || {
                    for (r_id, r_name) in refs {
                        let c_start = Instant::now();
                        if let Ok(created) =
                            compact_ref_once(meta.as_ref(), blobs.as_ref(), &policy, &r_id, &r_name)
                            && created > 0
                        {
                            counter!("gw_compactions_total").increment(created as u64);
                            histogram!("gw_compaction_duration_ms")
                                .record(c_start.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                });
            }

            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/x-git-receive-pack-result"),
                )],
                outcome.response_body,
            )
                .into_response()
        }
        Err(e) => {
            counter!("gw_pushes_total", "status" => "error").increment(1);
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

async fn serve_pack(
    State(state): State<Arc<AppState>>,
    Path(pack_id_hex): Path<String>,
) -> Response {
    let start = Instant::now();
    let pack_id = match PackId::from_hex(pack_id_hex) {
        Ok(id) => id,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };

    match state.pack_cache.get_pack(&pack_id).await {
        Ok(bytes) => {
            histogram!("gw_pack_serve_duration_ms").record(start.elapsed().as_secs_f64() * 1000.0);
            counter!("gw_pack_bytes_out_total").increment(bytes.len() as u64);
            let etag = format!("\"{pack_id}\"");
            (
                StatusCode::OK,
                [
                    (
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/x-git-packed-objects"),
                    ),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("public, max-age=31536000, immutable"),
                    ),
                    (
                        header::ETAG,
                        HeaderValue::from_str(&etag)
                            .unwrap_or_else(|_| HeaderValue::from_static("\"pack\"")),
                    ),
                ],
                bytes.as_ref().clone(),
            )
                .into_response()
        }
        Err(CacheError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, "packfile not found\n").into_response()
        }
        Err(CacheError::CircuitOpen { retry_after_secs }) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(
                header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after_secs.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("2")),
            )],
            "pack cache isolated: retry later\n",
        )
            .into_response(),
        Err(CacheError::Origin(msg)) => (StatusCode::BAD_GATEWAY, msg).into_response(),
    }
}

/// Resolves a revision string (either a 40/64-char hex OID or a branch name like `main`).
pub(crate) fn resolve_rev_oid(
    state: &AppState,
    repo_id: &RepoId,
    rev: &str,
) -> Result<Oid, String> {
    if let Ok(oid) = Oid::from_hex(rev) {
        return Ok(oid);
    }
    let full_ref = if rev.starts_with("refs/") {
        rev.to_string()
    } else {
        format!("refs/heads/{rev}")
    };
    let ref_name = RefName::new(full_ref).map_err(|e| e.to_string())?;
    state
        .meta
        .get_latest_ref(repo_id, &ref_name)
        .map_err(|e| e.to_string())?
        .map(|rv| rv.tip_oid)
        .ok_or_else(|| format!("ref or commit not found: {rev}"))
}

async fn agent_tree_root(
    State(state): State<Arc<AppState>>,
    Path((repo, rev)): Path<(String, String)>,
) -> Response {
    agent_tree_inner(state, repo, rev, String::new()).await
}

async fn agent_tree_path(
    State(state): State<Arc<AppState>>,
    Path((repo, rev, path)): Path<(String, String, String)>,
) -> Response {
    agent_tree_inner(state, repo, rev, path).await
}

async fn agent_tree_inner(
    state: Arc<AppState>,
    repo: String,
    rev: String,
    path: String,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let commit_oid = match resolve_rev_oid(&state, &repo_id, &rev) {
        Ok(oid) => oid,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    match state.derived_index.list_tree(&commit_oid, &path) {
        Ok(entries) => {
            histogram!("gw_agent_api_duration_ms", "endpoint" => "tree")
                .record(start.elapsed().as_secs_f64() * 1000.0);
            Json(json!({ "commit": commit_oid.as_str(), "path": path, "entries": entries }))
                .into_response()
        }
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn agent_blob(
    State(state): State<Arc<AppState>>,
    Path((repo, rev, path)): Path<(String, String, String)>,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let commit_oid = match resolve_rev_oid(&state, &repo_id, &rev) {
        Ok(oid) => oid,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    match state.derived_index.read_blob(&commit_oid, &path) {
        Ok(bytes) => {
            histogram!("gw_agent_api_duration_ms", "endpoint" => "blob")
                .record(start.elapsed().as_secs_f64() * 1000.0);
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                )],
                bytes,
            )
                .into_response()
        }
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn agent_diff(
    State(state): State<Arc<AppState>>,
    Path((repo, base, head)): Path<(String, String, String)>,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let base_oid = match resolve_rev_oid(&state, &repo_id, &base) {
        Ok(oid) => oid,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    let head_oid = match resolve_rev_oid(&state, &repo_id, &head) {
        Ok(oid) => oid,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    match state.derived_index.diff_commits(&base_oid, &head_oid) {
        Ok(files) => {
            histogram!("gw_agent_api_duration_ms", "endpoint" => "diff")
                .record(start.elapsed().as_secs_f64() * 1000.0);
            Json(json!({
                "base": base_oid.as_str(),
                "head": head_oid.as_str(),
                "files": files
            }))
            .into_response()
        }
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn agent_merge_base(
    State(state): State<Arc<AppState>>,
    Path((repo, a, b)): Path<(String, String, String)>,
) -> Response {
    let start = Instant::now();
    let repo_id = normalize_repo_id(&repo);
    let oid_a = match resolve_rev_oid(&state, &repo_id, &a) {
        Ok(oid) => oid,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    let oid_b = match resolve_rev_oid(&state, &repo_id, &b) {
        Ok(oid) => oid,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    let mb = state.derived_index.merge_base(&oid_a, &oid_b);
    histogram!("gw_agent_api_duration_ms", "endpoint" => "merge_base")
        .record(start.elapsed().as_secs_f64() * 1000.0);
    Json(json!({
        "a": oid_a.as_str(),
        "b": oid_b.as_str(),
        "merge_base": mb.map(|o| o.as_str().to_string())
    }))
    .into_response()
}
