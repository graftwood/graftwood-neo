use std::fmt;

use crate::error::{GwError, Result};

/// Monotonically increasing version sequence per `(RepoId, RefName)`.
pub type VersionSeq = u64;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoId(pub String);

impl RepoId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RefName(String);

impl RefName {
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let s = name.into();
        if s.is_empty()
            || !s.starts_with("refs/")
            || s.contains("..")
            || s.ends_with('/')
            || s.contains("//")
        {
            return Err(GwError::InvalidRefName(s));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Git object identifier (40-char hex SHA-1 or 64-char hex SHA-256).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Oid(String);

impl Oid {
    pub fn from_hex(hex: impl Into<String>) -> Result<Self> {
        let s = hex.into();
        let valid_len = s.len() == 40 || s.len() == 64;
        if !valid_len || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(GwError::InvalidOid(s));
        }
        Ok(Self(s.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Content-addressed identifier (SHA-256 hex) for an immutable packfile blob.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackId(String);

impl PackId {
    pub fn from_hex(hex: impl Into<String>) -> Result<Self> {
        let s = hex.into();
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(GwError::InvalidPackId(s));
        }
        Ok(Self(s.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Pointer to a specific version of a ref, used to express causal dependencies.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RefVersionId {
    pub ref_name: RefName,
    pub seq: VersionSeq,
}

/// A single atomic update to a Git reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefVersion {
    pub repo_id: RepoId,
    pub ref_name: RefName,
    pub seq: VersionSeq,
    pub tip_oid: Oid,
    pub prev_oid: Option<Oid>,
    /// Immutable L0 packfile written by this push.
    pub pack_id: PackId,
    /// Earlier ref versions (e.g., trunk base) that this L0 packfile delta-depends on.
    pub causal_deps: Vec<RefVersionId>,
}

/// An immutable packfile covering a contiguous range `[start_seq, end_seq]` on a single ref.
/// Level 0 represents a raw push packfile; levels 1..=4 represent LSM-compacted covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cover {
    pub repo_id: RepoId,
    pub ref_name: RefName,
    pub level: u8,
    pub start_seq: VersionSeq,
    pub end_seq: VersionSeq,
    pub pack_id: PackId,
    pub byte_size: u64,
    pub object_count: u64,
}

/// Planned sequence of immutable packfiles to return via Git Protocol v2 `packfile-uri`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchPlan {
    pub packs: Vec<PackId>,
}
