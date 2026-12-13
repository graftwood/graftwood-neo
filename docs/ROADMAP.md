# Graftwood Neo — Detailed Phase Roadmap & Tasks

This document breaks down the implementation of **Graftwood Neo** (Pando-first Git backend + Scion operational patterns) into concrete, verifiable engineering tasks across Phases 1–4.

---

## Phase 0 — Foundation Scaffold (Completed)
- [x] Architecture specification (`docs/ARCHITECTURE.md`)
- [x] 10-crate Rust 2024 workspace layout (`gw-core` through `gw-server`)
- [x] Pure `std` domain model (`RepoId`, `RefName`, `Oid`, `PackId`, `RefVersion`, `Cover`) and traits (`MetaStore`, `BlobStore`, `DerivedWorker`)
- [x] Greedy $O(\log \Delta)$ cover planner (`gw-core::plan_covers`)
- [x] `InMemoryMetaStore`, `InMemoryBlobStore`, `LocalFsBlobStore`, and geometric `CompactionPolicy`
- [x] Seeded deterministic simulation harness (`gw-sim`) verifying per-ref CAS, causal closure, and cover completeness

---

## North-Star Performance Metrics & Baseline Benchmarks

To quantitatively prove performance gains over traditional Git servers (tracking the same axes reported by OpenAI Pando and Anthropic Scion), every phase ships with instrumentation and reproducible benchmarks against a **stock Git Smart HTTP (`git-http-backend`) baseline**:

| Metric | What It Measures | Target vs. Stock Git |
| :--- | :--- | :--- |
| **Push Latency (p50 / p95 / p99)** | End-to-end `git push` time under 1, 50, and 500 concurrent branch writers | **≥ 4–5× lower** p50/p99 under concurrency (no global ref contention) |
| **Fetch Latency & Server CPU** | Time & server CPU-ms per `git fetch` across 100+ concurrent CI/agent readers | **≥ 10× lower** server CPU (zero dynamic repacking via `packfile-uri`) |
| **Cache Hit Ratio** | % of packfile bytes served from `gw-cache` / node-proxy vs. origin `BlobStore` | **> 99%** on repeated CI / agent workloads |
| **Fetch Plan Amplification** | Number of packfiles returned for ref-version distance $\Delta$ | **$O(\log \Delta)$** (≤ 6 packs for $\Delta = 1000$) |
| **Metadata Tx Cost** | Push metadata latency & DB lock wait time | **$O(1)$**, flat as branch count grows from 10 → 100,000 |
| **Agent Read / Startup Latency** | Time to read a file or diff in Phase 3+ (zero-checkout vs. `git clone`) | **< 50 ms** (vs. seconds–minutes for full clone) |

---

## Phase 1 — MVP: End-to-End `git push` & `git fetch` via `packfile-uri` (Completed)

**Goal:** A stock `git` client can `git clone`, `git push`, and `git fetch` against a local `graftwood-server` backed by SQLite + Local FS, with stream-validated `L0` packfiles, `L0 → L1` cover compaction, and `packfile-uri` HTTP delivery.

### 1.1 Streaming Packfile Engine (`gw-pack`)
- [x] Add `sha1`, `sha2`, and `flate2` to `gw-pack`.
- [x] Implement single-pass `validate_pack`:
  - Verify `PACK` header, version (`2`/`3`), and object count.
  - Validate object entry framing (`commit`, `tree`, `blob`, `tag`, `OFS_DELTA`, `REF_DELTA`) and zlib stream integrity without unpacking to a local repo.
  - Verify trailing SHA-1 pack checksum while simultaneously computing content-addressed `PackId` (SHA-256).
  - Extract object metadata summary (object count, object OIDs, and external `REF_DELTA` base OIDs).
- [x] Implement `merge_packs` (`L0..Lk` → compacted cover) and `resolve_thin_packs` (keeping `L1..L4` base covers offloaded via `packfile-uri` even on fresh clones).
- [x] Unit tests for empty pack, corrupted SHA-1 trailer, delta copy/insert application, and deduplicated merging.

### 1.2 Persistent Metadata Store (`gw-meta`)
- [x] Add `rusqlite` (`bundled`) to `gw-meta`.
- [x] Design SQLite schema (`ref_heads`, `ref_versions`, `covers`, and `tip_oid` / range indexes).
- [x] Implement `SqliteMetaStore` adhering to `MetaStore` trait with WAL mode and `BEGIN IMMEDIATE` per-ref CAS semantics.
- [x] Run shared conformance test suite against both `InMemoryMetaStore` and `SqliteMetaStore`.

### 1.3 Git Protocol v2 Framing & State Machine (`gw-git`)
- [x] Implement Git pkt-line encoder/decoder (`0000` flush, `0001` delim, `0002` response-end, sideband-64k framing).
- [x] Implement `GET /<repo>.git/info/refs?service=git-upload-pack` (Protocol v2 capability advertisement: `version 2`, `ls-refs=unborn`, `fetch=packfile-uris`, `object-format=sha1`).
- [x] Implement `ls-refs` command handler with `ref-prefix` filtering, `symrefs`, and `unborn`.
- [x] Implement `fetch` command handler with `packfile-uris` + inline fallback and recursive causal dependency resolution.
- [x] Implement `git-receive-pack` (`push`) handler with optional Pando trunk-only base advertisement, streaming `L0` pack validation, per-ref CAS, and `report-status`.

### 1.4 Background Compactor (`gw-compactor`)
- [x] Implement `compact_ref_once` merging `L0 → L1..L4` covers idempotently off the push critical path.

### 1.5 HTTP Server, Metrics & Local Packfile Delivery (`gw-server` + `gw-cache`)
- [x] Add `tokio` + `axum` HTTP server to `gw-server` with transparent gzip request decoding.
- [x] Mount Git Smart HTTP routes (`/<repo>.git/info/refs`, `/<repo>.git/git-upload-pack`, `/<repo>.git/git-receive-pack`).
- [x] Mount immutable packfile route: `GET /packs/:pack_id` with `Cache-Control: public, max-age=31536000, immutable` and `ETag`.
- [x] Instrument Prometheus metrics at `GET /metrics` (`gw_push_duration_ms`, `gw_fetch_plan_duration_ms`, `gw_pack_serve_duration_ms`, `gw_compaction_duration_ms`, `gw_pushes_total`, `gw_cas_conflicts_total`, `gw_fetches_total`, `gw_pack_bytes_in_total`, `gw_pack_bytes_out_total`, `gw_fetch_plan_pack_count`).
- [x] Add CLI flags (`--listen`, `--data-dir`, `--cache-base-url`, `--trunk-only`, `--enable-compactor`).

### 1.6 Phase 1 Verification, Baseline Benchmark & Exit Gate
- [x] End-to-end integration test (`crates/gw-server/tests/e2e_git.rs`) driving real `git` CLI (`push` × 4 → `L0 → L1` compaction → `packfile-uri` `clone` → incremental branch `fetch` → CAS conflict rejection).
- [x] Reproducible Phase 1 release benchmark (`crates/gw-server/examples/bench_phase1.rs`) measuring concurrent branch pushes, concurrent `packfile-uri` clones, and Prometheus `/metrics`.
- [x] GitHub Actions CI workflow (`.github/workflows/ci.yml`) running `cargo fmt --check`, `cargo clippy -D warnings`, and `cargo test --workspace --all-targets`.

---

## Phase 2 — Scale, Reliability & Formal Verification (Completed)

**Goal:** Production-ready horizontal scalability (Postgres + S3), multi-level `L1..L4` compaction, Express-style regional caching with failure isolation, and formal/simulation verification.

### 2.1 Production Storage Backends (`gw-meta` & `gw-store`)
- [x] Implement `PostgresMetaStore` (`--features postgres`) with row-level `SELECT ... FOR UPDATE` per-ref CAS.
- [x] Implement `S3BlobStore` (`--features s3` via `object_store`) supporting AWS S3, GCS, R2, and MinIO.

### 2.2 Multi-Level Compaction & Garbage Collection (`gw-compactor`)
- [x] Extend compaction to geometric `L1..L4` covers with `LeaseManager` / `InMemoryLeaseManager` (`crates/gw-compactor/src/lease.rs`) preventing duplicate work across replicas.
- [x] Implement safe garbage collection (`crates/gw-compactor/src/gc.rs`) pruning superseded lower-level covers beyond `retain_recent_versions` and reclaiming crashed-push orphan packs while protecting `active_fetch_packs`.

### 2.3 Express Regional Cache & Failure-Domain Isolation (`gw-cache`)
- [x] Build `ExpressCache` and standalone `graftwood-cache` HTTP binary:
  - Byte-bounded in-memory LRU cache (`lru.rs`).
  - SHA-256 virtual-node consistent-hashing ring (`ring.rs`).
  - **Singleflight request coalescing** (`tokio::sync::watch`) coalescing concurrent misses to 1 origin read.
  - **Scion failure-domain isolation:** Circuit breaker returning `503 Service Unavailable` + `Retry-After` on origin outages while serving warm LRU hits.
- [x] Wire `ExpressCache` into `gw-server` and add Grafana dashboard JSON (`docs/dashboards/graftwood-overview.json`) with cache/singleflight/circuit-breaker metrics.

### 2.4 Formal Specification & Chaos Simulation (`gw-sim` + `specs/`)
- [x] Write TLA+ specification (`specs/CausalRefStore.tla` & `specs/CausalRefStore.cfg`) modeling per-ref pushes, crashed pushes, compaction, GC, and invariants (`CausalClosure`, `CoverCompleteness`, `SafeGcNoDanglingLeases`).
- [x] Upgrade `gw-sim` with fault-injection chaos tests (crashed-push orphan packs, multi-level `L1..L3` compaction, safe GC under active fetch leases, and $O(\log \Delta)$ fetch-plan assertions).
- [x] Update CI to verify `--all-features` (`postgres`, `s3`) with `clippy -D warnings`.

### 2.5 Phase 2 Exit Gate
- [x] All 24 workspace unit, conformance, singleflight/circuit-breaker, chaos simulation, and E2E `git` tests pass with zero warnings.
- [x] Benchmark confirms **20× origin bandwidth reduction** (`1,091` origin bytes read for `21,820` bytes served across 20 concurrent CI clones) and **7.4× faster** pack serve p50 (`0.0057ms` vs `0.042ms`).

---

## Phase 3 — Scion-Inspired Agent Ergonomics & Derived Data (Completed)

**Goal:** Bring Scion's thin-client, zero-checkout, and fast-history advantages to AI agents and CI pipelines without breaking standard Git compatibility.

### 3.1 Async Recursive Derived Data Framework (`gw-derived`)
- [x] Build `DerivedIndex` (`crates/gw-derived/src/index.rs`) implementing `DerivedWorker` off the $O(1)$ write path.
- [x] Implement recursive derived structures:
  - **Commit-Graph & Generation Numbers:** Fast `merge_base(a, b)` and ancestry traversal without unpacking packfiles.
  - **Changed-Path Bloom Filters (`bloom.rs`):** Per-commit 256-bit Bloom filter over modified file paths & parent directories for $O(1)$ negative filtering.
  - **Object & Tree Manifest Index:** Powers sub-millisecond random object lookups, zero-checkout reads, and partial-clone promisor fetches.

### 3.2 Git Partial Clone & Sparse Workflows (`gw-git`)
- [x] Support Git Protocol v2 object filters (`--filter=blob:none`, `--filter=tree:0`) in `upload-pack` (`fetch=packfile-uris filter`).
- [x] Serve on-demand promisor object fetches using `DerivedIndex::get_object`.

### 3.3 Node-Local Composable Cache Proxy (`gw-cache`)
- [x] Add `--mode=node-proxy` to `graftwood-cache` for host-local shared immutable packfile caching across agent containers.

### 3.4 Zero-Checkout Read-Only Agent API (`gw-server`)
- [x] Expose lightweight HTTP endpoints powered by `DerivedIndex` (resolving either OIDs or branch names):
  - `GET /api/v1/repos/{repo}/tree/{rev}` and `GET /api/v1/repos/{repo}/tree/{rev}/{*path}` — list directory entries without cloning.
  - `GET /api/v1/repos/{repo}/blob/{rev}/{*path}` — stream a single file without cloning.
  - `GET /api/v1/repos/{repo}/diff/{base}/{head}` — compute file-level diff server-side.
  - `GET /api/v1/repos/{repo}/merge-base/{a}/{b}` — compute merge-base via commit-graph.

### 3.5 Phase 3 Exit Gate & Benchmarks
- [x] Instrument derived data & agent API metrics: `gw_derived_compute_ms{worker}`, `gw_derived_objects_indexed_total`, `gw_agent_api_duration_ms{endpoint}`.
- [x] E2E verification (`e2e_phase3_partial_clone_and_zero_checkout_agent_apis`): zero-checkout blob/tree/diff/merge-base completes in **<50ms** with zero local clone, Bloom filter accurately filters untouched paths, and real `git clone --filter=blob:none --sparse` + `git sparse-checkout set` succeeds end-to-end.

---

## Phase 4 — Server-Side Mutations & Agent Merge Queue (Completed)

**Goal:** Eliminate the "clone → rebase → conflict → retry" loop when `main` moves thousands of times per day.

### 4.1 Server-Side Commit & Merge Engine (`gw-derived` + `gw-pack`)
- [x] Implement canonical Git tree serialization (`serialize_tree`), commit serialization (`serialize_commit`), and nested `build_tree_hierarchy` in `gw-pack`.
- [x] Implement in-memory 3-way tree merge (`merge_file_maps`) in `gw-derived` with deterministic sorted conflict reporting.
- [x] Synthesize minimal valid Git v2 `L0` packfiles containing only new blobs, trees, and commits, indexing into `DerivedIndex` prior to per-ref CAS commit for zero-window visibility.

### 4.2 Agent Write API & Merge Queue (`gw-server`)
- [x] `POST /api/v1/repos/{repo}/commits` — submit file updates/deletions directly via JSON without a local Git working copy, with automatic per-ref CAS retry on concurrent writers.
- [x] `POST /api/v1/repos/{repo}/merge` — server-side 3-way merge (`merge` / `squash`) onto `refs/heads/main` returning `409 Conflict` with structured `conflicts` JSON on overlapping edits.
- [x] Verified all server-synthesized commits are immediately fetchable by standard `git clone` / `git pull` via `packfile-uri` and pass `git fsck --full`.

### 4.3 Phase 4 Exit Gate & Benchmarks
- [x] Instrument server-side mutation metrics: `gw_server_commit_duration_ms`, `gw_server_commits_total`, `gw_server_cas_retries_total`, `gw_server_merge_duration_ms`, `gw_server_merges_total`, `gw_server_merge_conflicts_total`.
- [x] E2E benchmark (`e2e_phase4_50_concurrent_agents_server_side_commits_and_merge`): **50 concurrent simulated agents** landed non-overlapping edits onto `refs/heads/main` in **`0.27s` (`188.3 commits/s`)** with zero local clones and 100% `git fsck --full` integrity.

---

## Phase 5 — Agent Skills (`npx skills`) & GitHub Releases (Completed)

**Goal:** Make Graftwood Neo trivially installable for both humans (pre-built cross-platform GitHub Releases & containers) and AI coding agents (`npx skills`).

### 5.1 Agent Skills (`npx skills` Support)
- [x] Create `skills/graftwood-neo/SKILL.md` and `skills/graftwood-neo/references/api.md` following the Agent Skills specification so agents can install via `npx skills add graftwood/graftwood-neo`.
- [x] Document workflows for AI agents (Zero-Checkout Read APIs, `packfile-uri` / `--filter=blob:none --sparse`, server-side `POST /commits` & `POST /merge`, and Prometheus metrics).
- [x] Add skill frontmatter validation step to `.github/workflows/ci.yml`.

### 5.2 Automated GitHub Releases & Distribution
- [x] Add `.github/workflows/release.yml` triggered on semver tags (`v*.*.*`) and `workflow_dispatch`.
- [x] Cross-compile and archive `graftwood-server` and `graftwood-cache` binaries for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`.
- [x] Generate combined `SHA256SUMS.txt` and publish tarballs + auto-generated release notes to GitHub Releases.
- [x] Add multi-stage `Dockerfile` + GHCR multi-arch publishing (`linux/amd64`, `linux/arm64`) and `[package.metadata.binstall]` in `gw-server` and `gw-cache`.

### 5.3 Phase 5 Exit Gate
- [x] Validated `skills/graftwood-neo/SKILL.md` frontmatter and both `.github/workflows/ci.yml` & `.github/workflows/release.yml` YAML syntax.
- [x] Ready to tag `v0.1.0` to publish the first cross-platform GitHub Release and GHCR container image.

---

## Phase 6 — Upstream GitHub / Git Repository Sync (`gw-sync`) (Completed)

**Goal:** Enable teams to adopt Graftwood Neo alongside existing GitHub / GitLab repositories as a read-through CI/agent accelerator, bidirectional agent workspace + PR bridge, or primary backend mirroring out to GitHub.

### 6.1 Upstream Configuration & Webhook Security (`gw-sync`)
- [x] Implement `SyncMode` (`mirror_in`, `bidirectional`, `mirror_out`), `UpstreamConfig`, and `SyncRegistry` with OID-based webhook loop prevention.
- [x] Implement constant-time RFC 2104 HMAC-SHA256 verification (`verify_github_signature`) for GitHub's `X-Hub-Signature-256` webhook header.

### 6.2 Inbound & Outbound Sync Transport (`gw-sync` + `gw-server`)
- [x] Implement `sync_inbound_ref` (fetches upstream ref, packs self-contained Git v2 `L0` packfile, stores in `BlobStore`, indexes in `DerivedIndex`, commits via per-ref CAS).
- [x] Implement `sync_outbound_ref` (unpacks planned covers + causal deps and pushes finalized agent branches to upstream with `outbound_prefixes` policy enforcement and optional Bearer/PAT auth).
- [x] Mount server routes: `POST /api/v1/repos/{repo}/upstream`, `/sync/pull`, `/sync/push`, and `POST /webhooks/github/{repo}` with Prometheus metrics (`gw_sync_inbound_total`, `gw_sync_outbound_total`, `gw_sync_duration_ms`, `gw_sync_webhook_rejected_total`).

### 6.3 Phase 6 Exit Gate
- [x] E2E verification (`e2e_phase6_upstream_github_sync_and_webhook`): signed GitHub webhook pulls `main` into Graftwood Neo (rejecting invalid HMAC with `401`), skips duplicate deliveries via loop prevention, serves synced files via Zero-Checkout API, and pushes an agent branch outbound to the upstream bare repo passing `git fsck --full`.
