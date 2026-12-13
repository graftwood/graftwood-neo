//! Scion-inspired async recursive derived data workers.
//!
//! Decouples commit-graph skip lists, changed-path Bloom filters, and zero-checkout
//! file/diff indexes from the $O(1)$ `git push` write path.

pub mod bloom;
pub mod index;

pub use bloom::ChangedPathBloom;
pub use index::{CommitNode, DerivedIndex, DiffKind, FileDiff, TreeEntryInfo, merge_file_maps};

use std::sync::Arc;

use gw_core::{DerivedWorker, RefVersion, Result};

/// Registry dispatching newly committed `RefVersion` events to derived data workers.
#[derive(Default)]
pub struct DerivedRegistry {
    workers: Vec<Arc<dyn DerivedWorker>>,
}

impl DerivedRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, worker: Arc<dyn DerivedWorker>) {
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
        reg.register(Arc::new(CountingWorker(Arc::clone(&count))));
        reg.register(Arc::new(CountingWorker(Arc::clone(&count))));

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

    #[test]
    fn three_way_merge_handles_non_overlapping_and_detects_conflicts() {
        use std::collections::BTreeMap;

        let oid = |n: u64| Oid::from_hex(format!("{n:040x}")).unwrap();
        let mut base = BTreeMap::new();
        base.insert("a.rs".into(), oid(1));
        base.insert("b.rs".into(), oid(2));

        let mut ours = base.clone();
        ours.insert("a.rs".into(), oid(10)); // ours modified a.rs
        ours.insert("c.rs".into(), oid(30)); // ours added c.rs

        let mut theirs = base.clone();
        theirs.insert("b.rs".into(), oid(20)); // theirs modified b.rs
        theirs.insert("d.rs".into(), oid(40)); // theirs added d.rs

        let merged = merge_file_maps(&base, &ours, &theirs).unwrap();
        assert_eq!(merged.get("a.rs"), Some(&oid(10)));
        assert_eq!(merged.get("b.rs"), Some(&oid(20)));
        assert_eq!(merged.get("c.rs"), Some(&oid(30)));
        assert_eq!(merged.get("d.rs"), Some(&oid(40)));

        // Conflicting edit on a.rs
        theirs.insert("a.rs".into(), oid(99));
        let conflicts = merge_file_maps(&base, &ours, &theirs).unwrap_err();
        assert_eq!(conflicts, vec!["a.rs".to_string()]);
    }
}
