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

#[cfg(test)]
mod tests {
    use super::*;
    use gw_core::{Oid, PackId, RefName, RepoId};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingWorker(Arc<AtomicUsize>);

    impl DerivedWorker for CountingWorker {
        fn name(&self) -> &'static str {
            "counting"
        }
        fn on_ref_version(&self, _version: &RefVersion) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn registry_notifies_all_registered_workers() {
        let count = Arc::new(AtomicUsize::new(0));
        let mut reg = DerivedRegistry::new();
        reg.register(Box::new(CountingWorker(Arc::clone(&count))));
        reg.register(Box::new(CountingWorker(Arc::clone(&count))));

        let rv = RefVersion {
            repo_id: RepoId::new("r"),
            ref_name: RefName::new("refs/heads/main").unwrap(),
            seq: 1,
            tip_oid: Oid::from_hex(format!("{:040x}", 1)).unwrap(),
            prev_oid: None,
            pack_id: PackId::from_hex(format!("{:064x}", 1)).unwrap(),
            causal_deps: vec![],
        };
        reg.notify(&rv).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
