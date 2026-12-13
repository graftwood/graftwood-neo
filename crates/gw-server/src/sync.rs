//! Phase 6 HTTP handlers for upstream GitHub / Git repository synchronization & webhooks.

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use gw_core::{Oid, RefName};
use gw_sync::{
    GitHubPushEvent, SyncMode, UpstreamConfig, sync_inbound_ref, sync_outbound_ref,
    verify_github_signature,
};
use metrics::counter;
use serde::Deserialize;
use serde_json::json;

use crate::{AppState, normalize_repo_id};

#[derive(Debug, Deserialize)]
pub struct RegisterUpstreamRequest {
    pub upstream_url: String,
    #[serde(default)]
    pub mode: SyncMode,
    #[serde(default)]
    pub inbound_refs: Vec<String>,
    #[serde(default)]
    pub outbound_prefixes: Vec<String>,
    pub webhook_secret: Option<String>,
    pub auth_token_env: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PullRequest {
    pub ref_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PushRequest {
    pub source_ref: String,
    pub target_ref: Option<String>,
}

fn normalize_ref(raw: &str) -> Result<RefName, String> {
    let full = if raw.starts_with("refs/") {
        raw.to_string()
    } else {
        format!("refs/heads/{raw}")
    };
    RefName::new(full).map_err(|e| e.to_string())
}

/// `POST /api/v1/repos/{repo}/upstream`
pub async fn register_upstream(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    Json(req): Json<RegisterUpstreamRequest>,
) -> Response {
    let repo_id = normalize_repo_id(&repo);
    let cfg = UpstreamConfig {
        repo_id: repo_id.0.clone(),
        upstream_url: req.upstream_url,
        mode: req.mode,
        inbound_refs: if req.inbound_refs.is_empty() {
            vec!["refs/heads/main".to_string()]
        } else {
            req.inbound_refs
        },
        outbound_prefixes: if req.outbound_prefixes.is_empty() {
            vec!["refs/heads/".to_string()]
        } else {
            req.outbound_prefixes
        },
        webhook_secret: req.webhook_secret,
        auth_token_env: req.auth_token_env,
    };
    state.sync_registry.register(cfg.clone());
    (StatusCode::OK, Json(cfg)).into_response()
}

/// `POST /api/v1/repos/{repo}/sync/pull`
pub async fn trigger_pull(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    Json(req): Json<PullRequest>,
) -> Response {
    let repo_id = normalize_repo_id(&repo);
    let Some(cfg) = state.sync_registry.get(&repo_id) else {
        return (
            StatusCode::NOT_FOUND,
            format!("no upstream configured for repo {repo_id}"),
        )
            .into_response();
    };

    let targets: Vec<String> = match req.ref_name {
        Some(r) => vec![r],
        None => cfg.inbound_refs,
    };

    let mut results = Vec::new();
    for raw in targets {
        let ref_name = match normalize_ref(&raw) {
            Ok(r) => r,
            Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
        };
        let state_c = Arc::clone(&state);
        let repo_c = repo_id.clone();
        let res = tokio::task::spawn_blocking(move || {
            sync_inbound_ref(
                state_c.sync_registry.as_ref(),
                state_c.meta.as_ref(),
                state_c.blobs.as_ref(),
                state_c.derived_index.as_ref(),
                &repo_c,
                &ref_name,
            )
        })
        .await;

        match res {
            Ok(Ok(sr)) => results.push(sr),
            Ok(Err(e)) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }

    (StatusCode::OK, Json(json!({ "results": results }))).into_response()
}

/// `POST /api/v1/repos/{repo}/sync/push`
pub async fn trigger_push(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    Json(req): Json<PushRequest>,
) -> Response {
    let repo_id = normalize_repo_id(&repo);
    let source_ref = match normalize_ref(&req.source_ref) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    let target_ref = match req.target_ref {
        Some(t) => match normalize_ref(&t) {
            Ok(r) => r,
            Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
        },
        None => source_ref.clone(),
    };

    let state_c = Arc::clone(&state);
    let repo_c = repo_id.clone();
    let res = tokio::task::spawn_blocking(move || {
        sync_outbound_ref(
            state_c.sync_registry.as_ref(),
            state_c.meta.as_ref(),
            state_c.blobs.as_ref(),
            &repo_c,
            &source_ref,
            &target_ref,
        )
    })
    .await;

    match res {
        Ok(Ok(sr)) => (StatusCode::OK, Json(sr)).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `POST /webhooks/github/{repo}`
///
/// Verifies `X-Hub-Signature-256` HMAC when `webhook_secret` is configured, skips already-synced
/// OIDs (loop prevention), and pulls the updated ref from GitHub into Graftwood Neo.
pub async fn github_webhook(
    State(state): State<Arc<AppState>>,
    Path(repo): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let repo_id = normalize_repo_id(&repo);
    let Some(cfg) = state.sync_registry.get(&repo_id) else {
        return (
            StatusCode::NOT_FOUND,
            format!("no upstream configured for repo {repo_id}"),
        )
            .into_response();
    };

    if let Some(secret) = &cfg.webhook_secret {
        let sig_hdr = headers
            .get("x-hub-signature-256")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !verify_github_signature(secret, &body, sig_hdr) {
            counter!("gw_sync_webhook_rejected_total").increment(1);
            return (StatusCode::UNAUTHORIZED, "invalid webhook signature\n").into_response();
        }
    }

    let event: GitHubPushEvent = match serde_json::from_slice(&body) {
        Ok(ev) => ev,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")).into_response(),
    };

    let ref_name = match RefName::new(&event.git_ref) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };

    // Loop prevention: skip if we already pushed/pulled this exact OID.
    if let Ok(after_oid) = Oid::from_hex(&event.after)
        && state
            .sync_registry
            .is_already_synced(&repo_id, &ref_name, &after_oid)
    {
        return (
            StatusCode::OK,
            Json(json!({ "status": "skipped_already_synced", "ref": event.git_ref })),
        )
            .into_response();
    }

    let state_c = Arc::clone(&state);
    let repo_c = repo_id.clone();
    let res = tokio::task::spawn_blocking(move || {
        sync_inbound_ref(
            state_c.sync_registry.as_ref(),
            state_c.meta.as_ref(),
            state_c.blobs.as_ref(),
            state_c.derived_index.as_ref(),
            &repo_c,
            &ref_name,
        )
    })
    .await;

    match res {
        Ok(Ok(sr)) => (StatusCode::OK, Json(sr)).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
