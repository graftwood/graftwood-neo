//! S3-compatible immutable packfile `BlobStore` backed by `object_store` (AWS S3, MinIO, R2, GCS).

use std::sync::Arc;

use gw_core::{BlobStore, GwError, PackId, Result};
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjPath;
use object_store::{ObjectStore, PutPayload};
use tokio::runtime::Handle;

#[derive(Debug, Clone)]
pub struct S3Config {
    pub bucket: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub prefix: String,
    pub allow_http: bool,
}

pub struct S3BlobStore {
    store: Arc<dyn ObjectStore>,
    prefix: String,
    rt: Handle,
}

impl S3BlobStore {
    pub fn from_config(cfg: &S3Config, rt: Handle) -> Result<Self> {
        let mut builder = AmazonS3Builder::from_env()
            .with_bucket_name(&cfg.bucket)
            .with_region(&cfg.region)
            .with_allow_http(cfg.allow_http);
        if let Some(ep) = &cfg.endpoint {
            builder = builder.with_endpoint(ep);
        }
        let store = builder
            .build()
            .map_err(|e| GwError::Storage(format!("s3 init error: {e}")))?;
        Ok(Self {
            store: Arc::new(store),
            prefix: cfg.prefix.trim_matches('/').to_string(),
            rt,
        })
    }

    fn key_for(&self, pack_id: &PackId) -> ObjPath {
        let hex = pack_id.as_str();
        if self.prefix.is_empty() {
            ObjPath::from(format!("packs/{}/{}/{hex}.pack", &hex[0..2], &hex[2..4]))
        } else {
            ObjPath::from(format!(
                "{}/packs/{}/{}/{hex}.pack",
                self.prefix,
                &hex[0..2],
                &hex[2..4]
            ))
        }
    }
}

impl BlobStore for S3BlobStore {
    fn put_pack(&self, pack_id: &PackId, bytes: &[u8]) -> Result<()> {
        let path = self.key_for(pack_id);
        let payload = PutPayload::from_bytes(bytes.to_vec().into());
        let store = Arc::clone(&self.store);
        self.rt
            .block_on(async move { store.put(&path, payload).await })
            .map_err(|e| GwError::Storage(format!("s3 put error: {e}")))?;
        Ok(())
    }

    fn get_pack(&self, pack_id: &PackId) -> Result<Vec<u8>> {
        let path = self.key_for(pack_id);
        let store = Arc::clone(&self.store);
        let res = self.rt.block_on(async move { store.get(&path).await });
        match res {
            Ok(obj) => {
                let bytes = self
                    .rt
                    .block_on(async move { obj.bytes().await })
                    .map_err(|e| GwError::Storage(format!("s3 read error: {e}")))?;
                Ok(bytes.to_vec())
            }
            Err(object_store::Error::NotFound { .. }) => {
                Err(GwError::PackNotFound(pack_id.clone()))
            }
            Err(e) => Err(GwError::Storage(format!("s3 get error: {e}"))),
        }
    }

    fn exists(&self, pack_id: &PackId) -> Result<bool> {
        let path = self.key_for(pack_id);
        let store = Arc::clone(&self.store);
        match self.rt.block_on(async move { store.head(&path).await }) {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(GwError::Storage(format!("s3 head error: {e}"))),
        }
    }

    fn delete_pack(&self, pack_id: &PackId) -> Result<bool> {
        let path = self.key_for(pack_id);
        let store = Arc::clone(&self.store);
        match self.rt.block_on(async move { store.delete(&path).await }) {
            Ok(()) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(GwError::Storage(format!("s3 delete error: {e}"))),
        }
    }

    fn list_pack_ids(&self) -> Result<Vec<PackId>> {
        use object_store::ObjectMeta;
        let prefix_path = if self.prefix.is_empty() {
            ObjPath::from("packs")
        } else {
            ObjPath::from(format!("{}/packs", self.prefix))
        };
        let store = Arc::clone(&self.store);
        let metas: Vec<ObjectMeta> = self
            .rt
            .block_on(async move {
                let list = store.list_with_delimiter(Some(&prefix_path)).await?;
                Ok::<_, object_store::Error>(list.objects)
            })
            .map_err(|e| GwError::Storage(format!("s3 list error: {e}")))?;

        let mut ids = Vec::new();
        for m in metas {
            if let Some(file) = m.location.filename()
                && let Some(hex) = file.strip_suffix(".pack")
                && let Ok(id) = PackId::from_hex(hex)
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }
}
