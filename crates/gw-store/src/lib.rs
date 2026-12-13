//! Immutable content-addressed packfile blob store implementations.
//!
//! Includes `InMemoryBlobStore` (tests/sim), `LocalFsBlobStore` (single-node dev),
//! and optional `S3BlobStore` (`--features s3`) via `object_store`.

#[cfg(feature = "s3")]
pub mod s3;

#[cfg(feature = "s3")]
pub use s3::{S3BlobStore, S3Config};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use gw_core::{BlobStore, GwError, PackId, Result};

#[derive(Default)]
pub struct InMemoryBlobStore {
    blobs: RwLock<HashMap<PackId, Vec<u8>>>,
}

impl InMemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BlobStore for InMemoryBlobStore {
    fn put_pack(&self, pack_id: &PackId, bytes: &[u8]) -> Result<()> {
        let mut map = self
            .blobs
            .write()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        map.entry(pack_id.clone()).or_insert_with(|| bytes.to_vec());
        Ok(())
    }

    fn get_pack(&self, pack_id: &PackId) -> Result<Vec<u8>> {
        let map = self
            .blobs
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        map.get(pack_id)
            .cloned()
            .ok_or_else(|| GwError::PackNotFound(pack_id.clone()))
    }

    fn exists(&self, pack_id: &PackId) -> Result<bool> {
        let map = self
            .blobs
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        Ok(map.contains_key(pack_id))
    }

    fn delete_pack(&self, pack_id: &PackId) -> Result<bool> {
        let mut map = self
            .blobs
            .write()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        Ok(map.remove(pack_id).is_some())
    }

    fn list_pack_ids(&self) -> Result<Vec<PackId>> {
        let map = self
            .blobs
            .read()
            .map_err(|e| GwError::Storage(format!("lock poisoned: {e}")))?;
        Ok(map.keys().cloned().collect())
    }
}

/// Content-addressed local filesystem packfile store (`<root>/<aa>/<bb>/<pack_id>.pack`).
pub struct LocalFsBlobStore {
    root: PathBuf,
}

impl LocalFsBlobStore {
    pub fn new(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root).map_err(|e| GwError::Storage(e.to_string()))?;
        Ok(Self { root })
    }

    fn pack_path(&self, pack_id: &PackId) -> PathBuf {
        let hex = pack_id.as_str();
        self.root
            .join(&hex[0..2])
            .join(&hex[2..4])
            .join(format!("{hex}.pack"))
    }
}

impl BlobStore for LocalFsBlobStore {
    fn put_pack(&self, pack_id: &PackId, bytes: &[u8]) -> Result<()> {
        let path = self.pack_path(pack_id);
        if path.exists() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| GwError::Storage(e.to_string()))?;
        }
        let tmp = path.with_extension("pack.tmp");
        fs::write(&tmp, bytes).map_err(|e| GwError::Storage(e.to_string()))?;
        fs::rename(&tmp, &path).map_err(|e| GwError::Storage(e.to_string()))?;
        Ok(())
    }

    fn get_pack(&self, pack_id: &PackId) -> Result<Vec<u8>> {
        let path = self.pack_path(pack_id);
        fs::read(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                GwError::PackNotFound(pack_id.clone())
            } else {
                GwError::Storage(e.to_string())
            }
        })
    }

    fn exists(&self, pack_id: &PackId) -> Result<bool> {
        Ok(self.pack_path(pack_id).exists())
    }

    fn delete_pack(&self, pack_id: &PackId) -> Result<bool> {
        let path = self.pack_path(pack_id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(GwError::Storage(e.to_string())),
        }
    }

    fn list_pack_ids(&self) -> Result<Vec<PackId>> {
        let mut ids = Vec::new();
        collect_pack_ids(&self.root, &mut ids)?;
        Ok(ids)
    }
}

fn collect_pack_ids(dir: &Path, out: &mut Vec<PackId>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir).map_err(|e| GwError::Storage(e.to_string()))? {
        let entry = entry.map_err(|e| GwError::Storage(e.to_string()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_pack_ids(&path, out)?;
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && let Some(hex) = name.strip_suffix(".pack")
            && let Ok(id) = PackId::from_hex(hex)
        {
            out.push(id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn pack_id(n: u64) -> PackId {
        PackId::from_hex(format!("{n:064x}")).unwrap()
    }

    fn run_blob_conformance(store: &dyn BlobStore) {
        let id = pack_id(42);
        assert!(!store.exists(&id).unwrap());
        assert!(matches!(store.get_pack(&id), Err(GwError::PackNotFound(_))));

        let payload = b"PACK-test-bytes";
        store.put_pack(&id, payload).unwrap();
        assert!(store.exists(&id).unwrap());
        assert_eq!(store.get_pack(&id).unwrap(), payload);

        // Idempotent second write does not fail or corrupt stored bytes.
        store.put_pack(&id, payload).unwrap();
        assert_eq!(store.get_pack(&id).unwrap(), payload);
    }

    #[test]
    fn in_memory_blob_store_conformance() {
        run_blob_conformance(&InMemoryBlobStore::new());
    }

    #[test]
    fn local_fs_blob_store_conformance() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gw-store-test-{nanos}"));
        let store = LocalFsBlobStore::new(&dir).unwrap();
        run_blob_conformance(&store);
        let _ = fs::remove_dir_all(&dir);
    }
}
