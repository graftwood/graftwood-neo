use crate::error::Result;
use crate::types::{Cover, Oid, PackId, RefName, RefVersion, RepoId, VersionSeq};

/// Horizontally scalable metadata store tracking per-ref version chains and LSM covers.
///
/// Implementations must guarantee per-ref serializability (CAS on `expected_prev_oid`)
/// without requiring global repository-wide locks across unrelated refs.
pub trait MetaStore: Send + Sync {
    /// Atomically advance `(repo_id, ref_name)` if its current tip matches `expected_prev_oid`.
    /// Also records an L0 `Cover` for the newly created version.
    #[allow(clippy::too_many_arguments)]
    fn append_ref_version(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        expected_prev_oid: Option<&Oid>,
        new_tip_oid: Oid,
        pack_id: PackId,
        byte_size: u64,
        object_count: u64,
        causal_deps: Vec<crate::types::RefVersionId>,
    ) -> Result<RefVersion>;

    /// Fetch the latest `RefVersion` for a single ref.
    fn get_latest_ref(&self, repo_id: &RepoId, ref_name: &RefName) -> Result<Option<RefVersion>>;

    /// Fetch a specific `RefVersion` by sequence number.
    fn get_ref_version(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        seq: VersionSeq,
    ) -> Result<Option<RefVersion>>;

    /// Look up the latest `RefVersion` on `ref_name` whose tip matches `tip_oid`
    /// (used to map Git `have` OIDs to ref-version sequence numbers in $O(1)$).
    fn find_version_by_tip_oid(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        tip_oid: &Oid,
    ) -> Result<Option<RefVersion>>;

    /// Scoped ref listing (Scion lesson: avoid global ref scans by requiring a prefix).
    fn list_refs_with_prefix(&self, repo_id: &RepoId, prefix: &str) -> Result<Vec<RefVersion>>;

    /// Register a newly compacted `L1..Ln` cover.
    fn put_cover(&self, cover: Cover) -> Result<()>;

    /// List all covers (including L0) overlapping `(after_seq, up_to_seq]` for a ref.
    fn list_covers_in_range(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        after_seq: VersionSeq,
        up_to_seq: VersionSeq,
    ) -> Result<Vec<Cover>>;

    /// Remove a superseded cover record during safe garbage collection.
    fn delete_cover(
        &self,
        repo_id: &RepoId,
        ref_name: &RefName,
        level: u8,
        start_seq: VersionSeq,
        end_seq: VersionSeq,
    ) -> Result<bool>;
}

/// Content-addressed immutable blob store for L0 and compacted cover packfiles.
pub trait BlobStore: Send + Sync {
    /// Write an immutable packfile blob. Idempotent if `pack_id` already exists.
    fn put_pack(&self, pack_id: &PackId, bytes: &[u8]) -> Result<()>;

    /// Read an immutable packfile blob by its content-addressed ID.
    fn get_pack(&self, pack_id: &PackId) -> Result<Vec<u8>>;

    /// Check whether a packfile exists without transferring its bytes.
    fn exists(&self, pack_id: &PackId) -> Result<bool>;

    /// Delete an unreferenced packfile during safe garbage collection.
    /// Returns `true` if the pack existed and was deleted.
    fn delete_pack(&self, pack_id: &PackId) -> Result<bool>;

    /// List all stored packfile IDs (used by GC to detect orphaned packs from crashed pushes).
    fn list_pack_ids(&self) -> Result<Vec<PackId>>;
}

/// Scion-inspired async derived data worker (commit-graph, changed-path bloom filters, etc.).
pub trait DerivedWorker: Send + Sync {
    /// Name of this derived index (e.g., `"commit-graph"`, `"changed-paths"`).
    fn name(&self) -> &'static str;

    /// Compute or update derived state for a newly appended `RefVersion`.
    fn on_ref_version(&self, version: &RefVersion) -> Result<()>;
}
