//! Standalone Express-style regional packfile cache (`graftwood-cache`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use gw_cache::{CachePolicy, CacheServerState, ExpressCache, build_cache_router};
use gw_store::LocalFsBlobStore;
use metrics_exporter_prometheus::PrometheusBuilder;

#[derive(Parser, Debug)]
#[command(
    name = "graftwood-cache",
    about = "Express-style immutable packfile HTTP cache with singleflight, circuit breaker, and node-proxy mode"
)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8081")]
    listen: SocketAddr,

    /// Operating mode: `regional` (Express tier) or `node-proxy` (Scion-style host-local shared cache).
    #[arg(long, default_value = "regional")]
    mode: String,

    /// Directory containing origin content-addressed packfiles.
    #[arg(long)]
    origin_dir: PathBuf,

    /// Maximum in-memory LRU cache size in MiB.
    #[arg(long, default_value_t = 256)]
    max_memory_mib: usize,

    /// Consecutive origin errors before isolating with HTTP 503.
    #[arg(long, default_value_t = 5)]
    error_threshold: u32,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let metrics_handle = PrometheusBuilder::new().install_recorder()?;
    let origin = Arc::new(LocalFsBlobStore::new(&args.origin_dir)?);

    let policy = CachePolicy {
        max_memory_bytes: args.max_memory_mib * 1024 * 1024,
        error_threshold: args.error_threshold,
        open_duration: Duration::from_secs(5),
        retry_after_secs: 2,
    };

    let cache = Arc::new(ExpressCache::new(origin, policy));
    let state = Arc::new(CacheServerState {
        cache,
        metrics_handle: Some(metrics_handle),
    });

    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    println!(
        "graftwood-cache (mode={}) listening on http://{} (metrics at /metrics)",
        args.mode,
        listener.local_addr()?
    );
    axum::serve(listener, build_cache_router(state)).await?;
    Ok(())
}
