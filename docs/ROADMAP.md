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

## Phase 1 — MVP: End-to-End `git push` & `git fetch` via `packfile-uri`

**Goal:** A stock `git` client can `git clone`, `git push`, and `git fetch` against a local `graftwood-server` backed by SQLite + Local FS, with stream-validated `L0` packfiles, `L0 → L1` cover compaction, and `packfile-uri` HTTP delivery.

### 1.1 Streaming Packfile Engine (`gw-pack`)
- [ ] Add `sha2` and `gix-pack` / `gix-hash` (from `gitoxide`) to `gw-pack`.
- [ ] Implement single-pass `PackStreamValidator`:
  - Verify `PACK` header, version (`2`), and object count.
  - Validate object entry framing (`commit`, `tree`, `blob`, `tag`, `OFS_DELTA`, `REF_DELTA`) and zlib stream integrity without unpacking to a local repo.
  - Verify trailing SHA-1/SHA-256 pack checksum while simultaneously computing content-addressed `PackId` (SHA-256).
  - Extract object metadata summary (object count, root commit OIDs, and any external `REF_DELTA` base OIDs for causal dependency checks).
- [ ] Implement `merge_packs` (`L0..Lk` → compacted cover):
  - Read input packfiles from `BlobStore`, deduplicate objects by OID, and emit a valid self-contained Git v2 packfile + `PackId`.
- [ ] Unit tests using real `git pack-objects` fixtures (empty pack, thin pack with `REF_DELTA`, corrupted checksum, truncated stream).

### 1.2 Persistent Metadata Store (`gw-meta`)
- [ ] Add `rusqlite` (or `sqlx` with SQLite) behind a `sqlite` feature flag.
- [ ] Design SQLite schema & migrations:
  - `repos (repo_id PRIMARY KEY, default_branch, created_at)`
  - `ref_versions (repo_id, ref_name, seq, tip_oid, prev_oid, pack_id, causal_deps_json, created_at, PRIMARY KEY (repo_id, ref_name, seq))`
  - `ref_heads (repo_id, ref_name, latest_seq, tip_oid, PRIMARY KEY (repo_id, ref_name))` — enables $O(1)$ per-ref CAS transactions.
  - `covers (repo_id, ref_name, level, start_seq, end_seq, pack_id, byte_size, object_count, PRIMARY KEY (repo_id, ref_name, level, start_seq, end_seq))`
  - Index on `(repo_id, ref_name)` for fast `ref-prefix` queries (`ls-refs`).
- [ ] Implement `SqliteMetaStore` adhering to `MetaStore` trait with `BEGIN IMMEDIATE` per-ref CAS semantics.
- [ ] Run shared conformance test suite against both `InMemoryMetaStore` and `SqliteMetaStore`.

### 1.3 Git Protocol v2 Framing & State Machine (`gw-git`)
- [ ] Implement Git pkt-line encoder/decoder (`0000` flush, `0001` delim, `0002` response-end, sideband-64k framing).
- [ ] Implement `GET /<repo>.git/info/refs?service=git-upload-pack` (Protocol v2 capability advertisement: `version 2`, `ls-refs`, `fetch=packfile-uris`, `object-format=sha1`).
- [ ] Implement `ls-refs` command handler:
  - Enforce `ref-prefix` filtering (Scion lesson: never scan all refs when a prefix is requested).
  - Support `symrefs` (`HEAD -> refs/heads/main`) and `peel`.
- [ ] Implement `fetch` command handler:
  - Parse `want`, `have`, `done`, and `packfile-uris https,http`.
  - Resolve `have` OIDs to the client's known `RefVersion` sequence(s) and causal dependencies.
  - Run `plan_covers` across the ref and its causal trunk dependencies to collect the minimal ordered list of `PackId`s.
  - Emit Protocol v2 `packfile-uris` section (content-addressed HTTP URLs) followed by an empty inline `packfile` section (or fallback inline pack for clients without `packfile-uri` support).
- [ ] Implement `git-receive-pack` (`push`) handler:
  - **Trunk-only base advertisement (Pando):** Advertise only the trunk branch (`refs/heads/main`) and target ref tip so incoming feature-branch `L0` packfiles stay reusable.
  - Parse ref-update command lines (`old_oid new_oid ref_name`) + capabilities (`report-status`, `atomic`).
  - Stream incoming packfile through `gw-pack::PackStreamValidator` → `BlobStore::put_pack` *before* committing `MetaStore::append_ref_version`.
  - Return standard `report-status` (`unpack ok`, `ok <ref>` or `ng <ref> <reason>` on CAS conflict).

### 1.4 Background Compactor (`gw-compactor`)
- [ ] Implement async `CompactorWorker` loop:
  - Subscribe to new `RefVersion` events (or poll dirty refs).
  - Use `CompactionPolicy::find_missing_covers` to find eligible `L0 → L1` windows (e.g., every 4 pushes).
  - Merge packs via `gw-pack::merge_packs`, write cover to `BlobStore`, and register via `MetaStore::put_cover`.
  - Ensure full idempotency (safe to crash and restart mid-compaction).

### 1.5 HTTP Server, Metrics & Local Packfile Delivery (`gw-server` + `gw-cache`)
- [ ] Add `tokio` + `axum` HTTP server to `gw-server`.
- [ ] Mount Git Smart HTTP routes (`/<repo>.git/info/refs`, `/<repo>.git/git-upload-pack`, `/<repo>.git/git-receive-pack`).
- [ ] Mount immutable packfile route: `GET /packs/:pack_id` with `Cache-Control: public, max-age=31536000, immutable` and `ETag`.
- [ ] Instrument core metrics from Day 1 (`metrics` + `metrics-exporter-prometheus` at `GET /metrics`):
  - Histograms: `gw_push_duration_ms`, `gw_pack_validate_duration_ms`, `gw_meta_cas_duration_ms`, `gw_fetch_plan_duration_ms`, `gw_pack_serve_duration_ms`.
  - Counters: `gw_pushes_total{status}`, `gw_cas_conflicts_total`, `gw_fetches_total`, `gw_pack_bytes_in_total`, `gw_pack_bytes_out_total`, `gw_compactions_total{level}`.
  - Gauges: `gw_fetch_plan_pack_count` (tracks $O(\log \Delta)$ behavior).
- [ ] Add CLI flags (`--listen`, `--data-dir`, `--cache-base-url`, `--enable-compactor`, `--metrics-listen`).

### 1.6 Phase 1 Verification, Baseline Benchmark & Exit Gate
- [ ] End-to-end integration test spawning `graftwood-server` and driving real `git` CLI commands:
  - `git init` → commit → `git push` (multiple commits across multiple branches).
  - Fresh `git clone` / `git fetch` using `packfile-uri`.
  - Trigger `L0 → L1` compaction and verify subsequent `git fetch` receives the single `L1` cover URI instead of 4 `L0` URIs.
  - Verify concurrent pushes to two different branches both succeed; concurrent conflicting pushes to the same branch reject the stale one cleanly with `non-fast-forward` / CAS error.
- [ ] Build reproducible Phase 1 benchmark harness (`gw-bench` or `benches/`):
  - Compare `graftwood-server` vs. stock `git-http-backend` on 10, 50, and 100 concurrent branch pushes and 100 concurrent fetches.
  - Record baseline JSON/Markdown report (p50/p95/p99 latency, server CPU time, peak RSS memory, packfile count per fetch) to track regressions across phases.

---

## Phase 2 — Scale, Reliability & Formal Verification

**Goal:** Production-ready horizontal scalability (Postgres + S3), multi-level `L1..L4` compaction, Express-style regional caching with failure isolation, and formal/simulation verification.

### 2.1 Production Storage Backends (`gw-meta` & `gw-store`)
- [ ] Implement `PostgresMetaStore` (`sqlx`) with connection pooling, row-level per-ref CAS (`UPDATE ref_heads ... WHERE tip_oid = $expected`), and prepared statements.
- [ ] Implement `S3BlobStore` (`object_store` crate) supporting AWS S3, GCS, and MinIO with multipart streaming uploads for large `L0`/cover packs.
- [ ] Add optional presigned URL generation mode (redirecting `packfile-uri` directly to S3/CDN when Express cache is bypassed).

### 2.2 Multi-Level Compaction & Garbage Collection (`gw-compactor`)
- [ ] Extend compaction to full geometric hierarchy (`L1` = 4, `L2` = 16, `L3` = 64, `L4` = 256 versions).
- [ ] Implement distributed lease/claim locking per `(repo_id, ref_name, level, range)` so multiple compactor replicas never duplicate work.
- [ ] Design safe **retention & GC policy**:
  - Track active fetch leases / grace windows before deleting superseded `L0` packs or unreferenced orphaned packs from failed pushes.
  - Never delete packs still referenced by live causal dependencies or active covers.

### 2.3 Express Regional Cache & Failure-Domain Isolation (`gw-cache`)
- [ ] Build standalone `graftwood-cache` HTTP service (Express-style):
  - In-memory + NVMe disk LRU cache for immutable packfiles.
  - Consistent-hashing ring routing across cache peers to maximize regional hit rates (>99%).
  - **Singleflight request coalescing:** 1,000 concurrent misses for the same `PackId` issue exactly 1 upstream `BlobStore` read.
  - **Scion failure-domain isolation:** Circuit breaker that returns `503 Service Unavailable` + jittered `Retry-After` when origin or cache health degrades, preventing thundering-herd cascades.
- [ ] Expand Prometheus metrics & Grafana dashboard JSON (`docs/dashboards/`):
  - Cache tier: `gw_cache_hits_total`, `gw_cache_misses_total`, `gw_cache_singleflight_coalesced_total`, `gw_cache_circuit_breaker_open`, `gw_cache_origin_bytes_total`.
  - Compaction & GC: `gw_compaction_lag_versions`, `gw_compaction_duration_ms{level}`, `gw_storage_amplification_ratio`, `gw_gc_reclaimed_bytes_total`.
  - DB contention: `gw_meta_pool_wait_ms`, `gw_meta_tx_retries_total`.

### 2.4 Formal Specification & Chaos Simulation (`gw-sim` + `specs/`)
- [ ] Write TLA+ specification (`specs/CausalRefStore.tla`) modeling:
  - Concurrent per-ref pushes, CAS retries, cross-ref causal dependencies, cover compaction, and pack GC.
  - Verify safety invariants: *Per-Ref Linearizability*, *Read-Your-Own-Write*, *Causal Closure (no dangling `PackId`)*, and *Cover Completeness*.
- [ ] Upgrade `gw-sim` with fault injection:
  - Simulated crash between `BlobStore::put_pack` and `MetaStore::append_ref_version` (orphan pack).
  - Simulated stale readers, delayed compaction, out-of-order cover registration, and cache `503` failures.
- [ ] Run continuous seeded fuzzing in CI (10,000+ operations per PR) + benchmark suite simulating 100+ concurrent agent pushes/fetches.

### 2.5 Phase 2 Exit Gate
- [ ] Zero invariant violations across 1M simulated ops with fault injection.
- [ ] Load test: 500 concurrent branch pushes sustain $O(1)$ p50/p99 latency with zero cross-branch lock contention.
- [ ] Cache tier demonstrates >99% hit rate and graceful `503` isolation under simulated origin outage.

---

## Phase 3 — Scion-Inspired Agent Ergonomics & Derived Data

**Goal:** Bring Scion's thin-client, zero-checkout, and fast-history advantages to AI agents and CI pipelines without breaking standard Git compatibility.

### 3.1 Async Recursive Derived Data Framework (`gw-derived`)
- [ ] Build durable event consumer reading newly committed `RefVersion`s off the write path.
- [ ] Implement recursive derived workers:
  - **Commit-Graph & Skip-List Index:** Fast `merge-base`, ancestry checks, and `git log` traversal without unpacking packfiles.
  - **Changed-Path Bloom Filters:** Instant path-history queries (`git log -- path/to/file`).
  - **Tree/Blob Manifest Index:** Lightweight OID → `(pack_id, offset, length)` index enabling sub-millisecond random object reads directly from immutable packfiles in `BlobStore` via HTTP byte-range requests.

### 3.2 Git Partial Clone & Sparse Workflows (`gw-git`)
- [ ] Support Git Protocol v2 object filters (`--filter=blob:none`, `--filter=tree:0`) in `upload-pack`.
- [ ] Serve on-demand promisor object fetches using the `gw-derived` OID → `(pack_id, offset, length)` index.

### 3.3 Node-Local Composable Cache Proxy (`gw-cache`)
- [ ] Add `--mode=node-proxy` to `graftwood-cache` so CI hosts and agent sandbox VMs run a lightweight local daemon sharing immutable `packfile-uri` downloads across all containers on the host.

### 3.4 Zero-Checkout Read-Only Agent API (`gw-server`)
- [ ] Expose lightweight HTTP/gRPC endpoints powered by `gw-derived` + byte-range packfile reads:
  - `GET /api/v1/repos/:repo/tree/:ref/*path` — list directory entries without cloning.
  - `GET /api/v1/repos/:repo/blob/:ref/*path` — stream a single file without cloning.
  - `GET /api/v1/repos/:repo/diff/:base..:head` — compute unified diff server-side.
  - `GET /api/v1/repos/:repo/merge-base/:a/:b` — compute merge-base via commit-graph skip list.

### 3.5 Phase 3 Exit Gate & Benchmarks
- [ ] Instrument derived data & agent API metrics: `gw_derived_lag_versions{worker}`, `gw_derived_compute_ms{worker}`, `gw_agent_api_duration_ms{endpoint}`, `gw_node_proxy_hit_ratio`.
- [ ] Benchmark: AI agent reads files, computes diffs, and finds merge-bases in **<50ms** with zero local `.git` clone (compare CPU, memory, network bytes, and wall-clock time against `git clone --depth=1`).
- [ ] `git clone --filter=blob:none --sparse` works end-to-end against `graftwood-server`.

---

## Phase 4 — Server-Side Mutations & Agent Merge Queue

**Goal:** Eliminate the "clone → rebase → conflict → retry" loop when `main` moves thousands of times per day.

### 4.1 Server-Side Commit & Merge Engine (`gw-git` + `gw-pack`)
- [ ] Implement in-memory 3-way tree merge (`merge_trees`) using the `gw-derived` OID byte-range index.
- [ ] Implement server-side `L0` packfile synthesis: build a minimal valid Git packfile containing only the new tree/commit/blob objects and commit it via `BlobStore::put_pack` + `MetaStore::append_ref_version`.

### 4.2 Agent Write API & Merge Queue (`gw-server`)
- [ ] `POST /api/v1/repos/:repo/commits` — submit a changeset (list of file path updates/deletions + parent ref) directly via API without a local Git working copy.
- [ ] `POST /api/v1/repos/:repo/merge` — server-side fast-forward, squash, or rebase-and-land onto `refs/heads/main` with structured conflict reporting.
- [ ] Verify all server-synthesized commits are immediately fetchable by standard `git fetch` via `packfile-uri`.

### 4.3 Phase 4 Exit Gate & Benchmarks
- [ ] Instrument server-side mutation metrics: `gw_server_merge_duration_ms`, `gw_server_merge_conflicts_total`, `gw_merge_queue_depth`, `gw_merge_throughput_per_min`.
- [ ] Benchmark: 50 concurrent simulated agents land non-overlapping file edits to `refs/heads/main` via the server-side API—measure commits/sec and retry rate vs. traditional client-side `git pull --rebase && git push` loops, confirming 100% compatibility with standard `git pull`.
