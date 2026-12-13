//! Core domain types, storage traits, and pure cover-planning algorithms for Graftwood Neo.
//!
//! `gw-core` intentionally has zero external dependencies so it can be used directly inside
//! deterministic simulations (`gw-sim`), servers, and thin clients alike.

pub mod error;
pub mod planner;
pub mod traits;
pub mod types;

pub use error::{GwError, Result};
pub use planner::plan_covers;
pub use traits::{BlobStore, DerivedWorker, MetaStore};
pub use types::{
    Cover, FetchPlan, Oid, PackId, RefName, RefVersion, RefVersionId, RepoId, VersionSeq,
};
