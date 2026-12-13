//! Recursive async derived data index:
//! - Content-addressed object lookup (backing partial-clone promisor fetches & zero-checkout reads)
//! - Commit-graph with generation numbers (`merge_base`)
//! - Per-commit `ChangedPathBloom` filters
//! - Zero-checkout `list_tree`, `read_blob`, and `diff_commits`

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use gw_core::{BlobStore, DerivedWorker, GwError, Oid, RefVersion, Result};
use gw_pack::{ObjectKind, extract_pack_all_objects, parse_commit, parse_tree};
use metrics::{counter, histogram};
use serde::Serialize;

use crate::bloom::ChangedPathBloom;

#[derive(Debug, Clone)]
pub struct CommitNode {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub generation: u64,
    pub message: String,
    pub changed_paths: ChangedPathBloom,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TreeEntryInfo {
    pub mode: String,
    pub name: String,
    pub oid: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DiffKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub kind: DiffKind,
    pub old_oid: Option<String>,
    pub new_oid: Option<String>,
}

#[derive(Default)]
struct InnerIndex {
    objects: HashMap<Oid, (ObjectKind, Vec<u8>)>,
    commits: HashMap<Oid, CommitNode>,
}

/// Thread-safe Scion-inspired derived data index populated asynchronously off the push path.
pub struct DerivedIndex {
    blobs: Arc<dyn BlobStore>,
    inner: RwLock<InnerIndex>,
}

impl DerivedIndex {
    pub fn new(blobs: Arc<dyn BlobStore>) -> Self {
        Self {
            blobs,
            inner: RwLock::new(InnerIndex::default()),
        }
    }

    /// Directly index raw packfile bytes (useful for tests or catch-up indexing).
    pub fn index_pack_bytes(&self, pack_bytes: &[u8]) -> Result<usize> {
        let start = Instant::now();
        let snapshot = {
            let guard = self
                .inner
                .read()
                .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
            guard.objects.clone()
        };

        let extracted = extract_pack_all_objects(pack_bytes, &snapshot)?;
        let count = extracted.len();

        let mut guard = self
            .inner
            .write()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;

        let mut new_commits = Vec::new();
        for (oid, kind, data) in extracted {
            if kind == ObjectKind::Commit && !guard.commits.contains_key(&oid) {
                new_commits.push((oid.clone(), data.clone()));
            }
            guard.objects.entry(oid).or_insert((kind, data));
        }

        // Compute recursive derived metadata (generation numbers + changed-path Bloom filters).
        for (commit_oid, raw) in new_commits {
            if let Ok(parsed) = parse_commit(&raw) {
                let gen_num = parsed
                    .parents
                    .iter()
                    .filter_map(|p| guard.commits.get(p).map(|n| n.generation))
                    .max()
                    .unwrap_or(0)
                    + 1;

                let mut bloom = ChangedPathBloom::new();
                let new_files =
                    flatten_tree_map(&guard.objects, &parsed.tree, "").unwrap_or_default();
                let old_files = parsed
                    .parents
                    .first()
                    .and_then(|p| guard.commits.get(p))
                    .and_then(|parent_node| {
                        flatten_tree_map(&guard.objects, &parent_node.tree, "").ok()
                    })
                    .unwrap_or_default();

                for (path, oid) in &new_files {
                    if old_files.get(path) != Some(oid) {
                        bloom.insert_path(path);
                    }
                }
                for path in old_files.keys() {
                    if !new_files.contains_key(path) {
                        bloom.insert_path(path);
                    }
                }

                guard.commits.insert(
                    commit_oid,
                    CommitNode {
                        tree: parsed.tree,
                        parents: parsed.parents,
                        generation: gen_num,
                        message: parsed.message,
                        changed_paths: bloom,
                    },
                );
            }
        }

        counter!("gw_derived_objects_indexed_total").increment(count as u64);
        histogram!("gw_derived_compute_ms", "worker" => "derived-index")
            .record(start.elapsed().as_secs_f64() * 1000.0);
        Ok(count)
    }

    /// Look up any indexed Git object by OID (used for partial-clone promisor fetches).
    pub fn get_object(&self, oid: &Oid) -> Option<(ObjectKind, Vec<u8>)> {
        self.inner.read().ok()?.objects.get(oid).cloned()
    }

    /// $O(1)$ changed-path Bloom filter check for a commit.
    pub fn path_might_have_changed(&self, commit_oid: &Oid, path: &str) -> bool {
        self.inner
            .read()
            .ok()
            .and_then(|g| {
                g.commits
                    .get(commit_oid)
                    .map(|c| c.changed_paths.might_contain(path))
            })
            .unwrap_or(true)
    }

    /// Computes the lowest common ancestor (`merge-base`) of commits `a` and `b` via the commit-graph.
    pub fn merge_base(&self, a: &Oid, b: &Oid) -> Option<Oid> {
        let guard = self.inner.read().ok()?;
        let ancestors_a = collect_ancestors(&guard.commits, a);
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(b.clone());

        let mut best: Option<(u64, Oid)> = None;
        while let Some(curr) = queue.pop_front() {
            if !visited.insert(curr.clone()) {
                continue;
            }
            if ancestors_a.contains(&curr) {
                let gen_num = guard.commits.get(&curr).map(|n| n.generation).unwrap_or(0);
                if best
                    .as_ref()
                    .is_none_or(|(best_gen, _)| gen_num > *best_gen)
                {
                    best = Some((gen_num, curr.clone()));
                }
                continue;
            }
            if let Some(node) = guard.commits.get(&curr) {
                for p in &node.parents {
                    queue.push_back(p.clone());
                }
            }
        }
        best.map(|(_, oid)| oid)
    }

    /// Zero-checkout directory listing at `(commit_oid, path)`.
    pub fn list_tree(&self, commit_oid: &Oid, path: &str) -> Result<Vec<TreeEntryInfo>> {
        let guard = self
            .inner
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        let commit = guard
            .commits
            .get(commit_oid)
            .ok_or_else(|| GwError::Storage(format!("commit not indexed: {commit_oid}")))?;

        let target_tree_oid = resolve_path_oid(&guard.objects, &commit.tree, path, true)?;
        let (kind, raw) = guard
            .objects
            .get(&target_tree_oid)
            .ok_or_else(|| GwError::Storage(format!("tree object missing: {target_tree_oid}")))?;
        if *kind != ObjectKind::Tree {
            return Err(GwError::Storage(format!(
                "path '{path}' is not a directory"
            )));
        }

        let entries = parse_tree(raw)?;
        Ok(entries
            .into_iter()
            .map(|e| TreeEntryInfo {
                mode: e.mode,
                name: e.name,
                oid: e.oid.as_str().to_string(),
                is_dir: e.is_dir,
            })
            .collect())
    }

    /// Zero-checkout file read at `(commit_oid, path)`.
    pub fn read_blob(&self, commit_oid: &Oid, path: &str) -> Result<Vec<u8>> {
        let guard = self
            .inner
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        let commit = guard
            .commits
            .get(commit_oid)
            .ok_or_else(|| GwError::Storage(format!("commit not indexed: {commit_oid}")))?;

        let target_oid = resolve_path_oid(&guard.objects, &commit.tree, path, false)?;
        let (kind, raw) = guard
            .objects
            .get(&target_oid)
            .ok_or_else(|| GwError::Storage(format!("blob object missing: {target_oid}")))?;
        if *kind != ObjectKind::Blob {
            return Err(GwError::Storage(format!("path '{path}' is not a file")));
        }
        Ok(raw.clone())
    }

    /// Zero-checkout server-side file-level diff between `base_commit` and `head_commit`.
    pub fn diff_commits(&self, base_commit: &Oid, head_commit: &Oid) -> Result<Vec<FileDiff>> {
        let guard = self
            .inner
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        let base_node = guard
            .commits
            .get(base_commit)
            .ok_or_else(|| GwError::Storage(format!("base commit not indexed: {base_commit}")))?;
        let head_node = guard
            .commits
            .get(head_commit)
            .ok_or_else(|| GwError::Storage(format!("head commit not indexed: {head_commit}")))?;

        let base_files = flatten_tree_map(&guard.objects, &base_node.tree, "")?;
        let head_files = flatten_tree_map(&guard.objects, &head_node.tree, "")?;

        let mut diffs = Vec::new();
        for (path, new_oid) in &head_files {
            match base_files.get(path) {
                None => diffs.push(FileDiff {
                    path: path.clone(),
                    kind: DiffKind::Added,
                    old_oid: None,
                    new_oid: Some(new_oid.as_str().to_string()),
                }),
                Some(old_oid) if old_oid != new_oid => diffs.push(FileDiff {
                    path: path.clone(),
                    kind: DiffKind::Modified,
                    old_oid: Some(old_oid.as_str().to_string()),
                    new_oid: Some(new_oid.as_str().to_string()),
                }),
                _ => {}
            }
        }
        for (path, old_oid) in &base_files {
            if !head_files.contains_key(path) {
                diffs.push(FileDiff {
                    path: path.clone(),
                    kind: DiffKind::Deleted,
                    old_oid: Some(old_oid.as_str().to_string()),
                    new_oid: None,
                });
            }
        }
        diffs.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(diffs)
    }

    /// Returns a flat `path -> blob_oid` snapshot for an indexed commit.
    pub fn flatten_commit_files(&self, commit_oid: &Oid) -> Result<BTreeMap<String, Oid>> {
        let guard = self
            .inner
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        let commit = guard
            .commits
            .get(commit_oid)
            .ok_or_else(|| GwError::Storage(format!("commit not indexed: {commit_oid}")))?;
        flatten_tree_map(&guard.objects, &commit.tree, "")
    }
}

/// 3-way file-level tree merge (`base`, `ours`, `theirs`).
///
/// Returns `Ok(merged_map)` when all paths merge cleanly, or `Err(conflict_paths)` listing
/// every conflicting file path in deterministic sorted order.
pub fn merge_file_maps(
    base: &BTreeMap<String, Oid>,
    ours: &BTreeMap<String, Oid>,
    theirs: &BTreeMap<String, Oid>,
) -> std::result::Result<BTreeMap<String, Oid>, Vec<String>> {
    let mut all_paths: HashSet<&String> = HashSet::new();
    all_paths.extend(base.keys());
    all_paths.extend(ours.keys());
    all_paths.extend(theirs.keys());

    let mut merged = BTreeMap::new();
    let mut conflicts = Vec::new();

    for path in all_paths {
        let b = base.get(path);
        let o = ours.get(path);
        let t = theirs.get(path);

        if o == t {
            if let Some(oid) = o {
                merged.insert(path.clone(), oid.clone());
            }
        } else if o == b {
            if let Some(oid) = t {
                merged.insert(path.clone(), oid.clone());
            }
        } else if t == b {
            if let Some(oid) = o {
                merged.insert(path.clone(), oid.clone());
            }
        } else {
            conflicts.push(path.clone());
        }
    }

    if conflicts.is_empty() {
        Ok(merged)
    } else {
        conflicts.sort();
        Err(conflicts)
    }
}

impl DerivedWorker for DerivedIndex {
    fn name(&self) -> &'static str {
        "derived-index"
    }

    fn on_ref_version(&self, version: &RefVersion) -> Result<()> {
        let pack_bytes = self.blobs.get_pack(&version.pack_id)?;
        let _ = self.index_pack_bytes(&pack_bytes)?;
        Ok(())
    }
}

fn collect_ancestors(commits: &HashMap<Oid, CommitNode>, start: &Oid) -> HashSet<Oid> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(start.clone());
    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr.clone()) {
            continue;
        }
        if let Some(node) = commits.get(&curr) {
            for p in &node.parents {
                queue.push_back(p.clone());
            }
        }
    }
    visited
}

fn resolve_path_oid(
    objects: &HashMap<Oid, (ObjectKind, Vec<u8>)>,
    root_tree: &Oid,
    path: &str,
    allow_empty: bool,
) -> Result<Oid> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        if allow_empty {
            return Ok(root_tree.clone());
        }
        return Err(GwError::Storage("empty file path".into()));
    }

    let mut current_oid = root_tree.clone();
    for segment in trimmed.split('/') {
        let (kind, raw) = objects
            .get(&current_oid)
            .ok_or_else(|| GwError::Storage(format!("tree object missing: {current_oid}")))?;
        if *kind != ObjectKind::Tree {
            return Err(GwError::Storage(format!(
                "path component '{segment}' parent is not a directory"
            )));
        }
        let entries = parse_tree(raw)?;
        let entry = entries
            .into_iter()
            .find(|e| e.name == segment)
            .ok_or_else(|| GwError::Storage(format!("path not found: {path}")))?;
        current_oid = entry.oid;
    }
    Ok(current_oid)
}

fn flatten_tree_map(
    objects: &HashMap<Oid, (ObjectKind, Vec<u8>)>,
    tree_oid: &Oid,
    prefix: &str,
) -> Result<BTreeMap<String, Oid>> {
    let mut out = BTreeMap::new();
    let Some((ObjectKind::Tree, raw)) = objects.get(tree_oid) else {
        return Ok(out);
    };
    for entry in parse_tree(raw)? {
        let full = if prefix.is_empty() {
            entry.name
        } else {
            format!("{prefix}/{}", entry.name)
        };
        if entry.is_dir {
            let sub = flatten_tree_map(objects, &entry.oid, &full)?;
            out.extend(sub);
        } else {
            out.insert(full, entry.oid);
        }
    }
    Ok(out)
}
