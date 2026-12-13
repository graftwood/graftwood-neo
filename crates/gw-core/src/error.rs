use std::fmt;

use crate::types::{Oid, PackId, RefName, RepoId};

pub type Result<T> = std::result::Result<T, GwError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GwError {
    InvalidRefName(String),
    InvalidOid(String),
    InvalidPackId(String),
    RefNotFound {
        repo_id: RepoId,
        ref_name: RefName,
    },
    PackNotFound(PackId),
    /// Per-ref CAS conflict: the branch moved concurrently before this push committed.
    CasConflict {
        repo_id: RepoId,
        ref_name: RefName,
        expected: Option<Oid>,
        actual: Option<Oid>,
    },
    /// Causal dependency referenced by a push does not exist in the metadata store.
    MissingCausalDep(String),
    /// Fetch planner could not find a contiguous cover/L0 chain for the requested range.
    IncompleteCoverChain {
        start_seq: u64,
        end_seq: u64,
        gap_at: u64,
    },
    Storage(String),
}

impl fmt::Display for GwError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRefName(r) => write!(f, "invalid ref name: {r}"),
            Self::InvalidOid(o) => write!(f, "invalid oid: {o}"),
            Self::InvalidPackId(p) => write!(f, "invalid pack id: {p}"),
            Self::RefNotFound { repo_id, ref_name } => {
                write!(f, "ref not found: {repo_id}/{ref_name}")
            }
            Self::PackNotFound(id) => write!(f, "packfile not found: {id}"),
            Self::CasConflict {
                repo_id,
                ref_name,
                expected,
                actual,
            } => write!(
                f,
                "CAS conflict on {repo_id}/{ref_name}: expected {expected:?}, actual {actual:?}"
            ),
            Self::MissingCausalDep(dep) => write!(f, "missing causal dependency: {dep}"),
            Self::IncompleteCoverChain {
                start_seq,
                end_seq,
                gap_at,
            } => write!(
                f,
                "incomplete cover chain for ({start_seq}, {end_seq}]: gap at seq {gap_at}"
            ),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
        }
    }
}

impl std::error::Error for GwError {}
