//! Per-ref causal metadata store implementations.
//!
//! Includes `InMemoryMetaStore` for deterministic simulation and testing.
//! Phase 1 adds SQLite (zero-config dev) and Phase 2 adds Postgres/KV backends.

use std::collections::HashMap;
use std::sync::RwLock;

use gw_core::{
    Cover, GwError, MetaStore, Oid, PackId, RefName, RefVersion, RefVersionId, RepoId, Result,
    VersionSeq,
};

#[derive(Default)]
struct RefState {
    versions: Vec<RefVersion>,
    covers: Vec<Cover>,
}

/// Thread-safe in-memory `MetaStore` enforcing per-ref CAS and causal dependency checks.
#[derive(Default)]
pub struct InMemoryMetaStore {
    /// Keyed by `(RepoId, RefName)`.
    refs: RwLock<HashMap<(RepoId, RefName), RefState>>,
}

impl InMemoryMetaStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MetaStore for InMemoryMetaStore {
    fn append_ref_version(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        expected_prev_oid: Option<&Oid>,
        new_tip_oid: Oid,
        pack_id: PackId,
        byte_size: u64,
        object_count: u64,
        causal_deps: Vec<RefVersionId>,
    ) -> Result<RefVersion> {
        let mut map = self
            .refs
            .write()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;

        // Verify all causal dependencies already exist before committing this ref version.
        for dep in &causal_deps {
            let dep_key = (repo_id.clone(), dep.ref_name.clone());
            let exists = map
                .get(&dep_key)
                .is_some_and(|st| dep.seq >= 1 && (dep.seq as usize) <= st.versions.len());
            if !exists {
                return Err(GwError::MissingCausalDep(format!(
                    "{}/{}@{}",
                    repo_id, dep.ref_name, dep.seq
                )));
            }
        }

        let key = (repo_id.clone(), ref_name.clone());
        let state = map.entry(key).or_default();
        let current_tip = state.versions.last().map(|v| &v.tip_oid);

        if current_tip != expected_prev_oid {
            return Err(GwError::CasConflict {
                repo_id: repo_id.clone(),
                ref_name: ref_name.clone(),
                expected: expected_prev_oid.cloned(),
                actual: current_tip.cloned(),
            });
        }

        let seq = (state.versions.len() as VersionSeq) + 1;
        let version = RefVersion {
            repo_id: repo_id.clone(),
            ref_name: ref_name.clone(),
            seq,
            tip_oid: new_tip_oid,
            prev_oid: expected_prev_oid.cloned(),
            pack_id: pack_id.clone(),
            causal_deps,
        };

        state.versions.push(version.clone());
        state.covers.push(Cover {
            repo_id: repo_id.clone(),
            ref_name: ref_name.clone(),
            level: 0,
            start_seq: seq,
            end_seq: seq,
            pack_id,
            byte_size,
            object_count,
        });

        Ok(version)
    }

    fn get_latest_ref(&self, repo_id: &RepoId, ref_name: &RefName) -> Result<Option<RefVersion>> {
        let map = self
            .refs
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        Ok(map
            .get(&(repo_id.clone(), ref_name.clone()))
            .and_then(|st| st.versions.last().cloned()))
    }

    fn get_ref_version(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        seq: VersionSeq,
    ) -> Result<Option<RefVersion>> {
        if seq == 0 {
            return Ok(None);
        }
        let map = self
            .refs
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        Ok(map
            .get(&(repo_id.clone(), ref_name.clone()))
            .and_then(|st| st.versions.get((seq - 1) as usize).cloned()))
    }

    fn list_refs_with_prefix(&self, repo_id: &RepoId, prefix: &str) -> Result<Vec<RefVersion>> {
        let map = self
            .refs
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        let mut results: Vec<RefVersion> = map
            .iter()
            .filter(|((r, name), _)| r == repo_id && name.as_str().starts_with(prefix))
            .filter_map(|(_, st)| st.versions.last().cloned())
            .collect();
        results.sort_by(|a, b| a.ref_name.cmp(&b.ref_name));
        Ok(results)
    }

    fn put_cover(&self, cover: Cover) -> Result<()> {
        let mut map = self
            .refs
            .write()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        let key = (cover.repo_id.clone(), cover.ref_name.clone());
        let state = map.get_mut(&key).ok_or_else(|| GwError::RefNotFound {
            repo_id: cover.repo_id.clone(),
            ref_name: cover.ref_name.clone(),
        })?;
        // Idempotent insert if exact (level, start_seq, end_seq) already exists.
        if !state.covers.iter().any(|c| {
            c.level == cover.level && c.start_seq == cover.start_seq && c.end_seq == cover.end_seq
        }) {
            state.covers.push(cover);
        }
        Ok(())
    }

    fn list_covers_in_range(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        after_seq: VersionSeq,
        up_to_seq: VersionSeq,
    ) -> Result<Vec<Cover>> {
        let map = self
            .refs
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        let Some(state) = map.get(&(repo_id.clone(), ref_name.clone())) else {
            return Ok(Vec::new());
        };
        Ok(state
            .covers
            .iter()
            .filter(|c| c.end_seq > after_seq && c.start_seq <= up_to_seq)
            .cloned()
            .collect())
    }
}
