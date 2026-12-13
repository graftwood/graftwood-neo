# Graftwood Neo

[![CI](https://github.com/graftwood/graftwood-neo/actions/workflows/ci.yml/badge.svg)](https://github.com/graftwood/graftwood-neo/actions/workflows/ci.yml)
[![Release](https://github.com/graftwood/graftwood-neo/actions/workflows/release.yml/badge.svg)](https://github.com/graftwood/graftwood-neo/actions/workflows/release.yml)
[![GitHub Release](https://img.shields.io/github/v/release/graftwood/graftwood-neo)](https://github.com/graftwood/graftwood-neo/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/graftwood/graftwood-neo/blob/master/Cargo.toml)
[![Rust](https://img.shields.io/badge/rust-2024%20edition-orange.svg)](https://www.rust-lang.org/)

An open-source, agent-scale, Git-compatible version control backend in Rust—modeled on **OpenAI Pando** with operational lessons from **Anthropic Scion**.

## Status
- **Phase 0 (Foundation Scaffold):** Completed
- **Phase 1 (MVP — Git Protocol v2, `packfile-uri`, SQLite, `L0 → L1` Compaction, Prometheus Metrics, CI):** Completed
- **Phase 2 (Scale & Reliability — Express Cache + Singleflight + Circuit Breaker, Compaction Leases, Safe GC, Postgres/S3 Backends, TLA+ Spec, Chaos Sim, Grafana Dashboard):** Completed
- **Phase 3 (Scion Agent Layer — Async Derived Data, Commit-Graph `merge-base`, Changed-Path Bloom Filters, Git Partial Clone `--filter=blob:none`, Node-Proxy Cache, Zero-Checkout Read APIs):** Completed
- **Phase 4 (Server-Side Mutations & Agent Merge Queue — 3-Way Tree Merge, `L0` Packfile Synthesis, `POST /commits` & `POST /merge`):** Completed
- **Phase 5 (Agent Skills `npx skills` & GitHub Releases — `skills/graftwood-neo`, Cross-Platform Releases, GHCR Docker, `cargo-binstall`):** Completed
- **Phase 6 (Upstream GitHub / Git Sync — `gw-sync`, Signed GitHub Webhooks, Read-Through / Bidirectional / Push-Mirror Topologies):** Completed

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
- [docs/ROADMAP.md](docs/ROADMAP.md) — Detailed task breakdown, metrics targets, and exit gates for Phases 1–5.
- [specs/CausalRefStore.tla](specs/CausalRefStore.tla) — TLA+ formal specification of causal consistency, compaction, and safe GC.
- [docs/dashboards/graftwood-overview.json](docs/dashboards/graftwood-overview.json) — Grafana dashboard for Prometheus `/metrics`.

## Installation

### 1. Pre-Built Binaries (GitHub Releases)

Download the archive for your platform from [GitHub Releases](https://github.com/graftwood/graftwood-neo/releases) (contains both `graftwood-server` and `graftwood-cache`):

| Platform | Target Triple |
| :--- | :--- |
| macOS (Apple Silicon) | `aarch64-apple-darwin` |
| macOS (Intel) | `x86_64-apple-darwin` |
| Linux (x86_64) | `x86_64-unknown-linux-gnu` |
| Linux (ARM64) | `aarch64-unknown-linux-gnu` |

```bash
VERSION=v0.1.0
TARGET=aarch64-apple-darwin   # replace with your target triple from the table above

curl -fSLO "https://github.com/graftwood/graftwood-neo/releases/download/${VERSION}/graftwood-neo-${VERSION}-${TARGET}.tar.gz"
curl -fSLO "https://github.com/graftwood/graftwood-neo/releases/download/${VERSION}/SHA256SUMS.txt"

# Verify checksum
grep "graftwood-neo-${VERSION}-${TARGET}.tar.gz" SHA256SUMS.txt | shasum -a 256 -c -

# Extract and install to /usr/local/bin
tar -xzf "graftwood-neo-${VERSION}-${TARGET}.tar.gz"
sudo mv "graftwood-neo-${VERSION}-${TARGET}"/graftwood-{server,cache} /usr/local/bin/
```

### 2. Cargo Binstall

If you have [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall) installed:

```bash
cargo binstall gw-server gw-cache
```

### 3. Docker (GHCR)

Multi-arch images (`linux/amd64`, `linux/arm64`) are published to GitHub Container Registry:

```bash
# Run graftwood-server with persistent SQLite + Local FS storage
docker run -d --name graftwood-server \
  -p 8080:8080 \
  -v graftwood-data:/var/lib/graftwood \
  ghcr.io/graftwood/graftwood-neo:latest

# Optional: run a standalone Express / node-proxy packfile cache
docker run -d --name graftwood-cache \
  -p 8081:8081 \
  -v graftwood-data:/var/lib/graftwood:ro \
  --entrypoint graftwood-cache \
  ghcr.io/graftwood/graftwood-neo:latest \
  --mode node-proxy --listen 0.0.0.0:8081 --origin-dir /var/lib/graftwood/packs
```

### 4. Build from Source

**Prerequisites:** Rust toolchain supporting Rust 2024 edition (`rustup update stable`) and `git >= 2.38` (for `packfile-uri` and partial-clone support).

```bash
git clone https://github.com/graftwood/graftwood-neo.git
cd graftwood-neo

# Build release binaries (SQLite + Local FS)
cargo build --release -p gw-server -p gw-cache

# Optional: enable PostgreSQL and/or S3 (object_store) production storage backends
cargo build --release --all-features -p gw-server -p gw-cache

# Run the full test suite (unit, SQLite conformance, chaos simulation, and real git E2E tests)
cargo test --workspace --all-targets
```

### 5. Install the Agent Skill (`npx skills`)

Give AI coding agents (Claude Code, Codex, Antigravity, Cursor, etc.) built-in instructions for Graftwood Neo's Zero-Checkout APIs, partial clones, and server-side merge queue:

```bash
npx skills add graftwood/graftwood-neo
```

## Quick Start

### Start the Server
```bash
graftwood-server --listen 127.0.0.1:8080 --data-dir ./graftwood-data
```

### Push & Clone with Stock `git` (`packfile-uri`)
```bash
# Push an existing repo (or a newly initialized one)
mkdir demo && cd demo && git init -b main
echo "hello graftwood" > README.md
git add . && git commit -m "initial commit"
git remote add origin http://127.0.0.1:8080/demo.git
git push origin main

# Clone using Git Protocol v2 + immutable packfile-uri covers
git -c protocol.version=2 -c fetch.uriprotocols=http,https \
  clone http://127.0.0.1:8080/demo.git demo-clone

# Or sparse partial clone (zero blobs downloaded until checkout)
git -c protocol.version=2 clone --filter=blob:none --sparse \
  http://127.0.0.1:8080/demo.git demo-sparse
```

### Use Zero-Checkout & Server-Side Mutation APIs
```bash
# Read a file with zero local clone
curl -fsS http://127.0.0.1:8080/api/v1/repos/demo/blob/main/README.md

# Commit an edit directly on the server (auto-retries CAS, 100% readable by `git pull`)
curl -fsS -X POST http://127.0.0.1:8080/api/v1/repos/demo/commits \
  -H "Content-Type: application/json" \
  -d '{"ref_name":"refs/heads/main","message":"agent edit","updates":{"agent.txt":"hi\n"}}'

# Inspect Prometheus metrics
curl -fsS http://127.0.0.1:8080/metrics
```

## Using with `git worktree` (Multi-Agent Runners)

Multi-agent runners (Claude Code, Codex, Cursor) commonly use `git worktree` to isolate parallel coding tasks locally. Graftwood Neo removes the four main bottlenecks that hit `git worktree` at agent scale:

```mermaid
flowchart LR
    subgraph Host["Agent Host / CI Runner"]
        WT1["Worktree 1 (Build & Test)"]
        WT2["Worktree 2..N (Build & Test)"]
        RO["Read-Only / Light Agents"]
        Proxy["graftwood-cache (node-proxy)"]
        WT1 -->|"Shared .git (--filter=blob:none)"| Proxy
        WT2 -->|"Shared .git (--filter=blob:none)"| Proxy
    end

    subgraph GW["Graftwood Neo (graftwood-server)"]
        GitV2["Git v2 (packfile-uri + O(1) Per-Ref CAS)"]
        AgentAPI["Zero-Checkout API & POST /merge"]
        Sync["gw-sync (Inbound Webhook / Outbound PRs)"]
    end

    subgraph Upstream["Upstream GitHub Repo"]
        GH["github.com/org/repo"]
    end

    Proxy -->|"Immutable L1..L4 Covers"| GitV2
    WT1 -->|"Parallel push agent/*"| GitV2
    WT2 -->|"Parallel push agent/*"| GitV2
    WT1 -->|"POST /merge"| AgentAPI
    RO -->|"GET /blob, /diff & POST /commits"| AgentAPI
    GH -->|"Signed push webhook (main)"| Sync
    Sync -->|"Push finalized pr/* branches"| GH
```

1. **Faster Worktree Creation & Smaller Disk Footprint:** Backing the parent repository with `--filter=blob:none --sparse` and `packfile-uri` (optionally via `graftwood-cache --mode node-proxy`) means each worktree only fetches blobs for its sparse paths while sharing immutable `L1..L4` covers across the host.
2. **Zero Push Contention Across Parallel Worktrees:** Per-ref causal consistency lets 20–50+ parallel worktrees push their respective `agent/*` branches simultaneously at $O(1)$ server latency (`~0.69ms` p50) without hitting global repository locks or GitHub rate limits—while `gw-sync` pushes only finalized `pr/*` branches upstream.
3. **No Local Rebase Retry Loops:** Instead of every worktree looping on `git fetch → git rebase origin/main → git push` as `main` moves, push once and call `POST /api/v1/repos/{repo}/merge` for millisecond server-side 3-way tree merges with automatic CAS retry.
4. **Skip Worktrees When No Local Build Is Needed:** Keep `git worktree` for agents that must compile and run tests locally (`cargo test`, `pytest`, `npm test`), and use the Zero-Checkout APIs (`GET /tree`, `GET /blob`, `GET /diff`, `POST /commits`) for read-only reviewers, planners, and lightweight edits.
