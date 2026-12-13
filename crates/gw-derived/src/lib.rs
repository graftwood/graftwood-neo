//! Scion-inspired async recursive derived data workers.
//!
//! Decouples commit-graph skip lists, changed-path Bloom filters, and optional zero-checkout
//! file/diff indexes from the $O(1)$ `git push` write path.

use gw_core::{DerivedWorker, RefVersion, Result};

/// Registry dispatching newly committed `RefVersion` events to derived data workers.
#[derive(Default)]
pub struct DerivedRegistry {
    workers: Vec<Box<dyn DerivedWorker>>,
}

impl DerivedRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, worker: Box<dyn DerivedWorker>) {
        self.workers.push(worker);
    }

    pub fn notify(&self, version: &RefVersion) -> Result<()> {
        for worker in &self.workers {
            worker.on_ref_version(version)?;
        }
        Ok(())
    }
}
