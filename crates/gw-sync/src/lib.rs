//! Upstream GitHub / Git repository synchronization (Phase 6).
//!
//! Supports three topologies:
//! - `mirror_in`: Read-through mirror / CI & agent accelerator (GitHub -> Graftwood).
//! - `bidirectional`: GitHub owns `main`; Graftwood owns `agent/*` and pushes `pr/*` outbound.
//! - `mirror_out`: Graftwood is primary; mirrors `main` outbound to GitHub.

pub mod config;
pub mod transport;
pub mod webhook;

pub use config::{SyncMode, SyncRegistry, UpstreamConfig};
pub use transport::{SyncResult, sync_inbound_ref, sync_outbound_ref};
pub use webhook::{GitHubPushEvent, compute_github_signature, verify_github_signature};
