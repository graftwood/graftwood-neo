//! Phase 1 reproducible baseline benchmark for Graftwood Neo.
//!
//! Measures p50/p95/p99 latency and throughput for:
//! 1. Concurrent multi-branch `git push` (agent-scale write workload)
//! 2. Concurrent `git clone` via Git Protocol v2 `packfile-uri` (CI read workload)
//!
//! Run with:
//!   cargo run --release -p gw-server --example bench_phase1

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gw_compactor::CompactionPolicy;
use gw_derived::DerivedRegistry;
use gw_git::GitConfig;
use gw_meta::SqliteMetaStore;
use gw_server::{AppState, build_router};
use gw_store::LocalFsBlobStore;
use metrics_exporter_prometheus::PrometheusBuilder;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Bench")
        .env("GIT_AUTHOR_EMAIL", "bench@graftwood.local")
        .env("GIT_COMMITTER_NAME", "Bench")
        .env("GIT_COMMITTER_EMAIL", "bench@graftwood.local")
        .args(args)
        .output()
        .expect("git execution failed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("gw-bench-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::main]
async fn main() {
    let root = temp_dir();
    let data_dir = root.join("server-data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let metrics_handle = PrometheusBuilder::new().install_recorder().unwrap();
    let meta = Arc::new(SqliteMetaStore::open(data_dir.join("meta.sqlite3")).unwrap());
    let blobs = Arc::new(LocalFsBlobStore::new(data_dir.join("packs")).unwrap());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let remote_url = format!("{base_url}/bench.git");

    let state = Arc::new(AppState {
        meta,
        blobs,
        git_config: GitConfig {
            cache_base_url: base_url.clone(),
            trunk_ref: "refs/heads/main".to_string(),
            trunk_only_advertisement: true, // Pando trunk-only mode
        },
        compaction_policy: CompactionPolicy::default(),
        enable_compactor: true,
        derived: Arc::new(DerivedRegistry::new()),
        metrics_handle: Some(metrics_handle.clone()),
    });

    let app = build_router(state);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Seed `main` with 4 commits so L1 cover [1..4] is compacted.
    let seed_repo = root.join("seed");
    std::fs::create_dir_all(&seed_repo).unwrap();
    run_git(&seed_repo, &["init", "-b", "main"]);
    run_git(&seed_repo, &["remote", "add", "origin", &remote_url]);
    for i in 1..=4 {
        std::fs::write(
            seed_repo.join(format!("mod_{i}.rs")),
            format!("pub fn f{i}() {{}}\n"),
        )
        .unwrap();
        run_git(&seed_repo, &["add", "."]);
        run_git(&seed_repo, &["commit", "-m", &format!("seed {i}")]);
        run_git(&seed_repo, &["push", "origin", "main"]);
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Benchmark 1: 20 concurrent agent branches pushing simultaneously.
    let n_writers = 20usize;
    let mut writer_dirs = Vec::with_capacity(n_writers);
    for i in 0..n_writers {
        let dir = root.join(format!("writer-{i}"));
        run_git(&root, &["clone", &remote_url, dir.to_str().unwrap()]);
        run_git(&dir, &["checkout", "-b", &format!("agent/task-{i}")]);
        std::fs::write(
            dir.join(format!("task_{i}.txt")),
            format!("agent output {i}\n"),
        )
        .unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-m", &format!("agent task {i}")]);
        writer_dirs.push((i, dir));
    }

    let push_wall_start = Instant::now();
    let mut handles = Vec::new();
    for (i, dir) in writer_dirs {
        handles.push(tokio::task::spawn_blocking(move || {
            let t0 = Instant::now();
            run_git(&dir, &["push", "origin", &format!("agent/task-{i}")]);
            t0.elapsed().as_secs_f64() * 1000.0
        }));
    }
    let mut push_latencies = Vec::with_capacity(n_writers);
    for h in handles {
        push_latencies.push(h.await.unwrap());
    }
    let push_wall_secs = push_wall_start.elapsed().as_secs_f64();
    push_latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());

    // Benchmark 2: 20 concurrent CI clones using `packfile-uri`.
    let n_readers = 20usize;
    let fetch_wall_start = Instant::now();
    let mut r_handles = Vec::new();
    for i in 0..n_readers {
        let root_c = root.clone();
        let url_c = remote_url.clone();
        r_handles.push(tokio::task::spawn_blocking(move || {
            let dst = root_c.join(format!("reader-{i}"));
            let t0 = Instant::now();
            run_git(
                &root_c,
                &[
                    "-c",
                    "protocol.version=2",
                    "-c",
                    "fetch.uriprotocols=http,https",
                    "clone",
                    &url_c,
                    dst.to_str().unwrap(),
                ],
            );
            t0.elapsed().as_secs_f64() * 1000.0
        }));
    }
    let mut fetch_latencies = Vec::with_capacity(n_readers);
    for h in r_handles {
        fetch_latencies.push(h.await.unwrap());
    }
    let fetch_wall_secs = fetch_wall_start.elapsed().as_secs_f64();
    fetch_latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());

    println!("=== Graftwood Neo Phase 1 Baseline Benchmark ===");
    println!(
        "Concurrent Pushes ({n_writers} branches): wall={:.2}s | throughput={:.1} pushes/s | p50={:.1}ms p95={:.1}ms p99={:.1}ms",
        push_wall_secs,
        n_writers as f64 / push_wall_secs,
        percentile(&push_latencies, 0.50),
        percentile(&push_latencies, 0.95),
        percentile(&push_latencies, 0.99),
    );
    println!(
        "Concurrent Clones ({n_readers} packfile-uri): wall={:.2}s | throughput={:.1} clones/s | p50={:.1}ms p95={:.1}ms p99={:.1}ms",
        fetch_wall_secs,
        n_readers as f64 / fetch_wall_secs,
        percentile(&fetch_latencies, 0.50),
        percentile(&fetch_latencies, 0.95),
        percentile(&fetch_latencies, 0.99),
    );
    println!("\n=== Prometheus /metrics snapshot ===");
    for line in metrics_handle.render().lines() {
        if line.starts_with("gw_") && !line.contains("_bucket") {
            println!("{line}");
        }
    }

    server.abort();
    let _ = std::fs::remove_dir_all(&root);
}
