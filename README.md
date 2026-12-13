# Graftwood Neo

An open-source, agent-scale, Git-compatible version control backend in Rust—modeled on **OpenAI Pando** with operational lessons from **Anthropic Scion**.

## Status
- **Phase 0 (Foundation Scaffold):** Completed
- **Phase 1 (MVP — Git Protocol v2, `packfile-uri`, SQLite, `L0 → L1` Compaction, Prometheus Metrics, CI):** Completed
- **Phase 2 (Scale & Reliability — Express Cache + Singleflight + Circuit Breaker, Compaction Leases, Safe GC, Postgres/S3 Backends, TLA+ Spec, Chaos Sim, Grafana Dashboard):** Completed
- **Phase 3 (Scion Agent Layer — Async Derived Data, Commit-Graph `merge-base`, Changed-Path Bloom Filters, Git Partial Clone `--filter=blob:none`, Node-Proxy Cache, Zero-Checkout Read APIs):** Completed
- **Phase 4 (Server-Side Mutations & Agent Merge Queue — 3-Way Tree Merge, `L0` Packfile Synthesis, `POST /commits` & `POST /merge`):** Completed
- **Phase 5 (Agent Skills `npx skills` & GitHub Releases — `skills/graftwood-neo`, Cross-Platform Releases, GHCR Docker, `cargo-binstall`):** Completed

## Highlights
- **Git Protocol v2 Compatible:** Works with stock `git` clients via `packfile-uri` (+ inline fallback), scoped `ls-refs`, and streaming `receive-pack` with optional trunk-only base advertisement.
- **Per-Ref Causal Consistency:** Zero global repository locks—concurrent pushes to unrelated branches never contend.
- **Immutable `L0` Packfiles & LSM Covers:** Stream-validated pushes compacted asynchronously into $O(\log \Delta)$ fetch covers (`L1..L4`) with distributed lease coordination and safe GC.
- **Express Cache & Scion Failure Isolation:** `graftwood-cache` (and embedded server cache) with byte-bounded LRU, SHA-256 consistent-hashing ring, singleflight coalescing, and `503 Retry-After` circuit breaking.
- **Pluggable Storage:** In-memory, SQLite + Local FS (zero-config dev), and optional `--features postgres` / `--features s3` (`object_store`) for production.
- **Scion-Inspired Agent Layer:** Async `DerivedIndex` (commit-graph `merge-base`, 256-bit changed-path Bloom filters, object index), Git Protocol v2 partial clones (`--filter=blob:none`, `--filter=tree:0`) with on-demand promisor fetches, `<50ms` Zero-Checkout Read APIs (`/api/v1/repos/{repo}/{tree,blob,diff,merge-base}`), and Server-Side Mutations (`POST /commits` & `POST /merge` with 3-way tree merge & automatic CAS retry).
- **Formal & Chaos Verification:** TLA+ specification (`specs/CausalRefStore.tla`) and deterministic chaos simulation (`gw-sim`).

## Measured Baseline Benchmarks (`--release`)
Run `cargo run --release -p gw-server --example bench_phase1`:
- **20 concurrent agent branch pushes:** `96.8 pushes/s`, server-side `gw_push_duration_ms` **p50 = `0.69ms`**, **p99 = `2.04ms`**
- **20 concurrent `packfile-uri` CI clones (21 branches):** **20× origin bandwidth reduction** (`1,091` origin bytes read for `21,820` bytes served via LRU + singleflight coalescing), `gw_pack_serve_duration_ms` **p50 = `0.0057ms`**
- **`L0 → L1` compaction:** **`0.79ms`**
- **50 concurrent zero-clone agent commits (`POST /commits` onto `refs/heads/main`):** **`0.27s`** wall (**`188.3 commits/s`**), 100% `git fsck --full` verified

## Documentation
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — System design, data model, consistency invariants, and crate layout.
- [docs/ROADMAP.md](docs/ROADMAP.md) — Detailed task breakdown, metrics targets, and exit gates for Phases 1–4.
- [specs/CausalRefStore.tla](specs/CausalRefStore.tla) — TLA+ formal specification of causal consistency, compaction, and safe GC.
- [docs/dashboards/graftwood-overview.json](docs/dashboards/graftwood-overview.json) — Grafana dashboard for Prometheus `/metrics`.

## Quick Start

### Install the Agent Skill (`npx skills`)
Give AI coding agents (Claude Code, Codex, Antigravity, Cursor, etc.) built-in knowledge of Graftwood Neo's Zero-Checkout APIs, partial clones, and server-side merge queue:

```bash
npx skills add graftwood/graftwood-neo
```

### Install Pre-Built Binaries (GitHub Releases / Docker)
Download pre-built macOS/Linux archives and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/graftwood/graftwood-neo/releases), install via `cargo-binstall`, or run via Docker:

```bash
docker run -p 8080:8080 -v graftwood-data:/var/lib/graftwood ghcr.io/graftwood/graftwood-neo:latest
```

### Build & Run from Source

```bash
# Run all unit, conformance, simulation, and real git CLI E2E tests
cargo test --workspace --all-targets

# Start a persistent local Git server with Prometheus metrics at /metrics
cargo run -p gw-server -- --listen 127.0.0.1:8080 --data-dir ./graftwood-data

# Run the standalone Express regional packfile cache
cargo run -p gw-cache -- --listen 127.0.0.1:8081 --origin-dir ./graftwood-data/packs
```
