//! Graftwood Neo CLI server entrypoint.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use gw_compactor::CompactionPolicy;
use gw_core::{BlobStore, MetaStore};
use gw_derived::DerivedRegistry;
use gw_git::GitConfig;
use gw_meta::{InMemoryMetaStore, SqliteMetaStore};
use gw_server::{AppState, build_router};
use gw_store::{InMemoryBlobStore, LocalFsBlobStore};
use metrics_exporter_prometheus::PrometheusBuilder;

#[derive(Parser, Debug)]
#[command(
    name = "graftwood-server",
    about = "Agent-scale Git Protocol v2 backend (Pando core + Scion operational patterns)"
)]
struct Args {
    /// Address to bind the HTTP/Git server to.
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,

    /// Directory for persistent SQLite metadata and content-addressed packfiles.
    /// If omitted, runs in ephemeral in-memory mode.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Public base URL advertised in `packfile-uri` responses.
    #[arg(long)]
    cache_base_url: Option<String>,

    /// Enable Pando trunk-only ref advertisement on `git-receive-pack`.
    #[arg(long, default_value_t = false)]
    trunk_only: bool,

    /// Enable background L0 -> L1..L4 cover compaction.
    #[arg(long, default_value_t = true)]
    enable_compactor: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    let metrics_handle = PrometheusBuilder::new().install_recorder()?;

    let (meta, blobs): (Arc<dyn MetaStore>, Arc<dyn BlobStore>) = match &args.data_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            let meta = SqliteMetaStore::open(dir.join("meta.sqlite3"))?;
            let blobs = LocalFsBlobStore::new(dir.join("packs"))?;
            (Arc::new(meta), Arc::new(blobs))
        }
        None => (
            Arc::new(InMemoryMetaStore::new()),
            Arc::new(InMemoryBlobStore::new()),
        ),
    };

    let cache_base_url = args
        .cache_base_url
        .unwrap_or_else(|| format!("http://{}", args.listen));

    let state = Arc::new(AppState {
        meta,
        blobs,
        git_config: GitConfig {
            cache_base_url,
            trunk_ref: "refs/heads/main".to_string(),
            trunk_only_advertisement: args.trunk_only,
        },
        compaction_policy: CompactionPolicy::default(),
        enable_compactor: args.enable_compactor,
        derived: Arc::new(DerivedRegistry::new()),
        metrics_handle: Some(metrics_handle),
    });

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    println!(
        "graftwood-server listening on http://{} (metrics at /metrics)",
        listener.local_addr()?
    );
    axum::serve(listener, app).await?;
    Ok(())
}
