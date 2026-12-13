//! End-to-end integration tests driving the real `git` CLI against `graftwood-server`.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_compactor::CompactionPolicy;
use gw_core::{MetaStore, RefName, RepoId};
use gw_derived::DerivedRegistry;
use gw_git::GitConfig;
use gw_meta::SqliteMetaStore;
use gw_server::{AppState, build_router};
use gw_store::LocalFsBlobStore;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Graftwood Test")
        .env("GIT_AUTHOR_EMAIL", "test@graftwood.local")
        .env("GIT_COMMITTER_NAME", "Graftwood Test")
        .env("GIT_COMMITTER_EMAIL", "test@graftwood.local")
        .args(args)
        .output()
        .expect("failed to execute git");
    assert!(
        out.status.success(),
        "git {:?} failed (status {:?})\nstdout: {}\nstderr: {}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("gw-e2e-{label}-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_git_push_compact_and_packfile_uri_clone() {
    let root = temp_dir("packfile-uri");
    let data_dir = root.join("server-data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let meta = Arc::new(SqliteMetaStore::open(data_dir.join("meta.sqlite3")).unwrap());
    let blobs = Arc::new(LocalFsBlobStore::new(data_dir.join("packs")).unwrap());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let state = Arc::new(AppState {
        meta: meta.clone(),
        blobs: blobs.clone(),
        git_config: GitConfig {
            cache_base_url: base_url.clone(),
            trunk_ref: "refs/heads/main".to_string(),
            trunk_only_advertisement: false,
        },
        compaction_policy: CompactionPolicy::default(), // fanout = 4 => L1 at seq 4
        enable_compactor: true,
        derived: Arc::new(DerivedRegistry::new()),
        metrics_handle: None,
    });

    let app = build_router(state);
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let remote_url = format!("{base_url}/demo.git");

    // 1. Initialize local repo and push 4 sequential commits to `main`.
    let repo_a = root.join("repo-a");
    std::fs::create_dir_all(&repo_a).unwrap();
    run_git(&repo_a, &["init", "-b", "main"]);
    run_git(&repo_a, &["remote", "add", "origin", &remote_url]);

    for i in 1..=4 {
        std::fs::write(
            repo_a.join(format!("file_{i}.txt")),
            format!("hello commit {i}\n"),
        )
        .unwrap();
        run_git(&repo_a, &["add", "."]);
        run_git(&repo_a, &["commit", "-m", &format!("commit {i}")]);
        run_git(&repo_a, &["push", "origin", "main"]);
    }

    // 2. Wait briefly for background L0 -> L1 compaction to register cover [1..4].
    let repo_id = RepoId::new("demo");
    let main_ref = RefName::new("refs/heads/main").unwrap();
    let mut compacted = false;
    for _ in 0..40 {
        let covers = meta
            .list_covers_in_range(&repo_id, &main_ref, 0, 4)
            .unwrap();
        if covers
            .iter()
            .any(|c| c.level == 1 && c.start_seq == 1 && c.end_seq == 4)
        {
            compacted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        compacted,
        "expected L1 cover [1..4] to be materialized by compactor"
    );

    // 3. Clone into a fresh workspace using Git Protocol v2 + `packfile-uri`.
    let repo_b = root.join("repo-b");
    run_git(
        &root,
        &[
            "-c",
            "protocol.version=2",
            "-c",
            "fetch.uriprotocols=http,https",
            "clone",
            &remote_url,
            repo_b.to_str().unwrap(),
        ],
    );

    // Verify all 4 files and commit history match verbatim.
    for i in 1..=4 {
        let content = std::fs::read_to_string(repo_b.join(format!("file_{i}.txt"))).unwrap();
        assert_eq!(content, format!("hello commit {i}\n"));
    }
    let log_count = run_git(&repo_b, &["rev-list", "--count", "HEAD"]);
    assert_eq!(log_count, "4");

    // 4. Push a feature branch from repo_a and fetch it incrementally from repo_b.
    run_git(&repo_a, &["checkout", "-b", "agent/task-1"]);
    std::fs::write(repo_a.join("agent.txt"), "generated by agent\n").unwrap();
    run_git(&repo_a, &["add", "agent.txt"]);
    run_git(&repo_a, &["commit", "-m", "agent commit"]);
    run_git(&repo_a, &["push", "origin", "agent/task-1"]);

    run_git(
        &repo_b,
        &[
            "-c",
            "protocol.version=2",
            "-c",
            "fetch.uriprotocols=http,https",
            "fetch",
            "origin",
            "agent/task-1",
        ],
    );
    let agent_file = run_git(&repo_b, &["show", "FETCH_HEAD:agent.txt"]);
    assert_eq!(agent_file, "generated by agent");

    // 5. Verify CAS conflict rejects a stale push to `main` cleanly.
    run_git(&repo_a, &["checkout", "main"]);
    std::fs::write(repo_a.join("file_5.txt"), "commit 5\n").unwrap();
    run_git(&repo_a, &["add", "file_5.txt"]);
    run_git(&repo_a, &["commit", "-m", "commit 5"]);
    run_git(&repo_a, &["push", "origin", "main"]);

    // repo_b is still at commit 4 on `main`, so pushing a diverging commit must fail.
    std::fs::write(repo_b.join("conflict.txt"), "diverging\n").unwrap();
    run_git(&repo_b, &["add", "conflict.txt"]);
    run_git(&repo_b, &["commit", "-m", "diverging commit"]);
    let push_out = Command::new("git")
        .current_dir(&repo_b)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["push", "origin", "main"])
        .output()
        .unwrap();
    assert!(
        !push_out.status.success(),
        "stale push to main should be rejected by per-ref CAS"
    );

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&root);
}
