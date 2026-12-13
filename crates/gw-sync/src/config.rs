//! Upstream repository configuration and loop-prevention registry.

use std::collections::HashMap;
use std::sync::RwLock;

use gw_core::{Oid, RefName, RepoId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// Read-through mirror: upstream (e.g., GitHub) -> Graftwood Neo.
    #[default]
    MirrorIn,
    /// Hybrid: GitHub owns `main` (inbound), Graftwood owns `agent/*` and pushes `pr/*` outbound.
    Bidirectional,
    /// Graftwood Neo is primary; mirrors `main` and tags outbound to upstream.
    MirrorOut,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamConfig {
    pub repo_id: String,
    pub upstream_url: String,
    #[serde(default)]
    pub mode: SyncMode,
    /// Refs to sync inbound (default: `["refs/heads/main"]`).
    #[serde(default = "default_inbound_refs")]
    pub inbound_refs: Vec<String>,
    /// Ref prefixes allowed to sync outbound (default: `["refs/heads/"]`).
    #[serde(default = "default_outbound_prefixes")]
    pub outbound_prefixes: Vec<String>,
    /// Optional GitHub webhook HMAC-SHA256 secret (`X-Hub-Signature-256`).
    pub webhook_secret: Option<String>,
    /// Optional environment variable name holding a Bearer/PAT token (e.g., `GITHUB_TOKEN`).
    pub auth_token_env: Option<String>,
}

fn default_inbound_refs() -> Vec<String> {
    vec!["refs/heads/main".to_string()]
}

fn default_outbound_prefixes() -> Vec<String> {
    vec!["refs/heads/".to_string()]
}

/// Thread-safe registry of upstream repo configs and synced tip OIDs (for webhook loop prevention).
#[derive(Default)]
pub struct SyncRegistry {
    configs: RwLock<HashMap<RepoId, UpstreamConfig>>,
    last_synced: RwLock<HashMap<(RepoId, RefName), Oid>>,
}

impl SyncRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, cfg: UpstreamConfig) {
        let id = RepoId::new(cfg.repo_id.clone());
        self.configs.write().unwrap().insert(id, cfg);
    }

    pub fn get(&self, repo_id: &RepoId) -> Option<UpstreamConfig> {
        self.configs.read().unwrap().get(repo_id).cloned()
    }

    /// Record the last OID pushed/pulled for `(repo_id, ref_name)` to prevent webhook echo loops.
    pub fn record_synced(&self, repo_id: &RepoId, ref_name: &RefName, oid: Oid) {
        self.last_synced
            .write()
            .unwrap()
            .insert((repo_id.clone(), ref_name.clone()), oid);
    }

    /// Returns `true` if `oid` was already synced for `(repo_id, ref_name)`.
    pub fn is_already_synced(&self, repo_id: &RepoId, ref_name: &RefName, oid: &Oid) -> bool {
        self.last_synced
            .read()
            .unwrap()
            .get(&(repo_id.clone(), ref_name.clone()))
            == Some(oid)
    }
}
