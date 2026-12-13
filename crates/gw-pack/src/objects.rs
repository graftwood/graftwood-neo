//! Git commit and tree binary parsers and serializers for derived indexing,
//! zero-checkout APIs, and server-side packfile synthesis.

use std::collections::BTreeMap;

use gw_core::{GwError, Oid, Result};

use crate::{ObjectKind, git_object_oid};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub name: String,
    pub oid: Oid,
    pub is_dir: bool,
}

/// Parses a raw Git commit object payload (`tree <oid>\nparent <oid>\n...\n\n<message>`).
pub fn parse_commit(data: &[u8]) -> Result<ParsedCommit> {
    let text = std::str::from_utf8(data)
        .map_err(|_| GwError::Storage("non-UTF8 Git commit object".into()))?;
    let (header_part, msg_part) = text.split_once("\n\n").unwrap_or((text, ""));

    let mut tree: Option<Oid> = None;
    let mut parents = Vec::new();

    for line in header_part.lines() {
        if let Some(t) = line.strip_prefix("tree ") {
            tree = Some(Oid::from_hex(t.trim())?);
        } else if let Some(p) = line.strip_prefix("parent ") {
            parents.push(Oid::from_hex(p.trim())?);
        }
    }

    let tree = tree.ok_or_else(|| GwError::Storage("commit object missing tree header".into()))?;
    Ok(ParsedCommit {
        tree,
        parents,
        message: msg_part.to_string(),
    })
}

/// Parses a raw Git binary tree object (`<mode> <name>\0<20-byte-raw-oid>` repeated).
pub fn parse_tree(data: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut pos = 0usize;

    while pos < data.len() {
        let space = data[pos..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| GwError::Storage("malformed Git tree entry: missing space".into()))?;
        let mode = std::str::from_utf8(&data[pos..pos + space])
            .map_err(|_| GwError::Storage("non-UTF8 mode in Git tree".into()))?
            .to_string();
        pos += space + 1;

        let nul = data[pos..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| GwError::Storage("malformed Git tree entry: missing NUL".into()))?;
        let name = std::str::from_utf8(&data[pos..pos + nul])
            .map_err(|_| GwError::Storage("non-UTF8 filename in Git tree".into()))?
            .to_string();
        pos += nul + 1;

        if pos + 20 > data.len() {
            return Err(GwError::Storage(
                "truncated 20-byte OID in Git tree entry".into(),
            ));
        }
        let oid = Oid::from_hex(hex::encode(&data[pos..pos + 20]))?;
        pos += 20;

        let is_dir = mode == "40000" || mode == "040000";
        entries.push(TreeEntry {
            mode,
            name,
            oid,
            is_dir,
        });
    }

    Ok(entries)
}

/// Serializes `entries` into canonical Git binary tree format.
///
/// Git sorts tree entries lexicographically by name, treating directory entries as if they
/// had a trailing `/` (required for `git fsck` strict tree-order validation).
pub fn serialize_tree(entries: &[TreeEntry]) -> Result<Vec<u8>> {
    let mut sorted = entries.to_vec();
    sorted.sort_by_key(git_tree_sort_key);

    let mut out = Vec::new();
    for entry in &sorted {
        // Git canonical tree mode for directories is "40000" (no leading zero).
        let mode = if entry.is_dir {
            "40000"
        } else {
            entry.mode.as_str()
        };
        out.extend_from_slice(mode.as_bytes());
        out.push(b' ');
        out.extend_from_slice(entry.name.as_bytes());
        out.push(0);
        let raw_oid = hex::decode(entry.oid.as_str())
            .map_err(|e| GwError::Storage(format!("invalid hex oid in tree: {e}")))?;
        if raw_oid.len() != 20 {
            return Err(GwError::Storage(
                "serialize_tree requires 20-byte SHA-1 OIDs".into(),
            ));
        }
        out.extend_from_slice(&raw_oid);
    }
    Ok(out)
}

fn git_tree_sort_key(e: &TreeEntry) -> Vec<u8> {
    let mut key = e.name.as_bytes().to_vec();
    if e.is_dir {
        key.push(b'/');
    }
    key
}

/// Serializes a Git commit object payload.
pub fn serialize_commit(
    tree: &Oid,
    parents: &[Oid],
    author_name: &str,
    author_email: &str,
    unix_timestamp: u64,
    message: &str,
) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(&format!("tree {tree}\n"));
    for p in parents {
        out.push_str(&format!("parent {p}\n"));
    }
    out.push_str(&format!(
        "author {author_name} <{author_email}> {unix_timestamp} +0000\n"
    ));
    out.push_str(&format!(
        "committer {author_name} <{author_email}> {unix_timestamp} +0000\n"
    ));
    out.push('\n');
    out.push_str(message);
    if !message.ends_with('\n') {
        out.push('\n');
    }
    out.into_bytes()
}

/// `(root_tree_oid, all_tree_objects)` produced by `build_tree_hierarchy`.
pub type TreeHierarchy = (Oid, Vec<(ObjectKind, Vec<u8>)>);

/// Builds a complete nested Git tree hierarchy from a flat `path -> blob_oid` map.
/// Returns `(root_tree_oid, all_tree_objects)` ready to pack into an `L0` packfile.
pub fn build_tree_hierarchy(files: &BTreeMap<String, Oid>) -> Result<TreeHierarchy> {
    #[derive(Default)]
    struct DirNode {
        files: BTreeMap<String, Oid>,
        dirs: BTreeMap<String, DirNode>,
    }

    let mut root = DirNode::default();
    for (path, oid) in files {
        let trimmed = path.trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let segments: Vec<&str> = trimmed.split('/').collect();
        let mut node = &mut root;
        for &dir_seg in &segments[..segments.len() - 1] {
            node = node.dirs.entry(dir_seg.to_string()).or_default();
        }
        node.files
            .insert(segments[segments.len() - 1].to_string(), oid.clone());
    }

    fn emit_dir(node: &DirNode, out_objs: &mut Vec<(ObjectKind, Vec<u8>)>) -> Result<Oid> {
        let mut entries = Vec::with_capacity(node.files.len() + node.dirs.len());
        for (name, oid) in &node.files {
            entries.push(TreeEntry {
                mode: "100644".to_string(),
                name: name.clone(),
                oid: oid.clone(),
                is_dir: false,
            });
        }
        for (name, sub) in &node.dirs {
            let sub_oid = emit_dir(sub, out_objs)?;
            entries.push(TreeEntry {
                mode: "40000".to_string(),
                name: name.clone(),
                oid: sub_oid,
                is_dir: true,
            });
        }
        let raw = serialize_tree(&entries)?;
        let oid = git_object_oid(ObjectKind::Tree, &raw);
        out_objs.push((ObjectKind::Tree, raw));
        Ok(oid)
    }

    let mut tree_objs = Vec::new();
    let root_oid = emit_dir(&root, &mut tree_objs)?;
    Ok((root_oid, tree_objs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commit_with_tree_and_parents() {
        let tree_hex = format!("{:040x}", 1);
        let p1_hex = format!("{:040x}", 2);
        let raw =
            format!("tree {tree_hex}\nparent {p1_hex}\nauthor A <a@b> 0 +0000\n\ninitial commit\n");
        let parsed = parse_commit(raw.as_bytes()).unwrap();
        assert_eq!(parsed.tree.as_str(), tree_hex);
        assert_eq!(parsed.parents.len(), 1);
        assert_eq!(parsed.parents[0].as_str(), p1_hex);
        assert_eq!(parsed.message, "initial commit\n");
    }

    #[test]
    fn parses_binary_tree_entries() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"100644 hello.txt\0");
        raw.extend_from_slice(&[0xab; 20]);
        raw.extend_from_slice(b"40000 src\0");
        raw.extend_from_slice(&[0xcd; 20]);

        let entries = parse_tree(&raw).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "hello.txt");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[1].name, "src");
        assert!(entries[1].is_dir);
    }

    #[test]
    fn serializes_nested_tree_hierarchy_with_canonical_git_order() {
        let mut files = BTreeMap::new();
        let b1 = git_object_oid(ObjectKind::Blob, b"a");
        let b2 = git_object_oid(ObjectKind::Blob, b"b");
        files.insert("foo-bar".to_string(), b1);
        files.insert("foo/nested.rs".to_string(), b2);

        let (root_oid, tree_objs) = build_tree_hierarchy(&files).unwrap();
        assert_eq!(tree_objs.len(), 2); // `foo` + root
        let root_raw = &tree_objs.last().unwrap().1;
        assert_eq!(git_object_oid(ObjectKind::Tree, root_raw), root_oid);
        let parsed = parse_tree(root_raw).unwrap();
        // Canonical Git sort: "foo-bar" ('-') MUST precede "foo/" ('/')!
        assert_eq!(parsed[0].name, "foo-bar");
        assert_eq!(parsed[1].name, "foo");
    }
}
