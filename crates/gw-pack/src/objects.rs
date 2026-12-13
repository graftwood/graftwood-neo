//! Git commit and tree binary parsers for derived indexing and zero-checkout APIs.

use gw_core::{GwError, Oid, Result};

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
}
