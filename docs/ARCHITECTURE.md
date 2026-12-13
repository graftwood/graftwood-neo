# Graftwood Neo — Architecture Specification

**Graftwood Neo** is an open-source, agent-scale, Git-compatible version control backend written in Rust.

It combines **OpenAI Pando's** core architecture (per-ref causal consistency, immutable `L0` packfiles, LSM-style cover compaction, and Git Protocol v2 `packfile-uri` delivery) with key operational lessons from **Anthropic Scion** (recursive async derived data, failure-domain cache isolation, node-local composable caches, scoped ref visibility, and optional zero-checkout agent APIs).

---

## 1. Design Principles

1. **100% Standard Git Client Compatibility (Pando):** Standard `git`, `jj`, CI runners, and coding agents work out of the box over Git Protocol v2.
2. **No Global Repository Locks (Pando):** Unrelated branches never contend on writes. Consistency is **per-ref serializable** and **causally consistent** across refs (no global cross-branch snapshot).
3. **Immutable Packfiles + LSM Covers (Pando):** Never unpack incoming pushes on the write path and never dynamically repack on the read path. Stream-validate pushes into immutable `L0` packfiles and compact them asynchronously into geometric covers (`L1`..`L4+`).
4. **Offload Bytes to Immutable HTTP Caches (Pando + Scion):** `git fetch` returns an empty inline pack plus content-addressed `packfile-uri` links. Regional and node-local caches use **singleflight coalescing** and **failure-domain isolation** (backoff on cache failure rather than cascading thundering herds to origin).
5. **Decoupled Async Derived Data (Scion):** Commit-graph skip lists, changed-path Bloom filters, and optional zero-checkout file/diff indexes are computed asynchronously as recursive functions of parent commits—never blocking `git push`.
6. **Correctness by Construction (Pando):** Core state transitions are pure, deterministic, and tested via a seeded deterministic simulation harness (`gw-sim`) alongside formal invariants.

---

## 2. System Topology

```mermaid
flowchart LR
    subgraph Clients["Clients (Humans, CI, AI Agents)"]
        GitPush["git push"]
        GitFetch["git fetch (Protocol v2)"]
        AgentAPI["Agent Zero-Checkout API (Phase 3+)"]
    end

    subgraph Frontend["gw-server"]
        GitGW["gw-git (receive-pack / upload-pack)"]
        DerivedAPI["Zero-Checkout Read API"]
    end

    subgraph Edge["gw-cache (Express-style + Node Proxy)"]
        Cache["Content-Addressed HTTP Cache (Singleflight + Circuit Breaker)"]
    end

    subgraph Storage["Pluggable Storage Layer"]
        Meta["gw-meta (SQLite / Postgres / FDB)"]
        Blobs["gw-store (Local FS / S3 / GCS)"]
    end

    subgraph AsyncWorkers["Background Workers"]
        Compactor["gw-compactor (L0 -> L1..L4 Covers)"]
        Derived["gw-derived (Commit-Graph / Indexes)"]
    end

    GitPush -->|"Stream & Validate"| GitGW
    GitGW -->|"L0 Packfile"| Blobs
    GitGW -->|"O(1) Per-Ref CAS"| Meta

    GitFetch -->|"O(log Delta) Plan"| GitGW
    GitGW --> Meta
    GitGW -->|"Empty Pack + packfile-uri"| GitFetch
    GitFetch -->|"Parallel HTTP GET /packs/{id}"| Cache
    Cache -->|"Miss (Singleflight)"| Blobs

    Compactor --> Meta
    Compactor --> Blobs
    Derived --> Meta
    Derived --> Blobs
    AgentAPI --> DerivedAPI
    DerivedAPI --> Meta
    DerivedAPI --> Blobs
```

---

## 3. Core Data Model (`gw-core`)

### Identifiers
- `RepoId`: Unique repository identifier (UUID or tenant-scoped slug).
- `RefName`: Validated Git reference name (e.g., `refs/heads/main`, `refs/heads/agent/task-42`).
- `Oid`: 20-byte SHA-1 (or 32-byte SHA-256) Git object ID.
- `PackId`: Content-addressed SHA-256 digest of an immutable packfile blob.
- `VersionSeq`: Monotonically increasing `u64` per `(RepoId, RefName)`.

### Per-Ref Version Chain (`RefVersion`)
Every push to a branch appends a new `RefVersion` via a single-ref atomic Compare-And-Swap (CAS):

```rust
pub struct RefVersion {
    pub repo_id: RepoId,
    pub ref_name: RefName,
    pub seq: VersionSeq,                // strictly monotonic per ref (1, 2, 3...)
    pub tip_oid: Oid,                   // new branch tip commit
    pub prev_oid: Option<Oid>,          // expected previous tip (for CAS)
    pub pack_id: PackId,                // immutable L0 packfile written by this push
    pub causal_deps: Vec<RefVersionId>, // trunk/base ref versions this pack depends on
}
```

### LSM Covers (`Cover`)
A `Cover` is a compacted packfile spanning a contiguous range `[start_seq, end_seq]` of a single ref's version history at level `L1..L4`:

```rust
pub struct Cover {
    pub repo_id: RepoId,
    pub ref_name: RefName,
    pub level: u8,               // 0 = L0 push pack, 1..4 = compacted covers
    pub start_seq: VersionSeq,   // inclusive
    pub end_seq: VersionSeq,     // inclusive
    pub pack_id: PackId,
    pub byte_size: u64,
    pub object_count: u64,
}
```

### Consistency Invariants
1. **Per-Ref Linearizability:** For any fixed `(repo_id, ref_name)`, `seq` is strictly monotonic and CAS-guarded on `prev_oid`.
2. **Read-Your-Own-Write:** A client that pushes `seq = N` and immediately fetches sees `seq >= N`.
3. **Causal Closure:** Every `PackId` referenced by a `RefVersion` is durably written to `gw-store` *before* the `RefVersion` becomes visible in `gw-meta`, and all `causal_deps` exist prior to commit.
4. **No Global Snapshot Guarantee:** Concurrent updates to `refs/heads/a` and `refs/heads/b` do not block each other; a multi-ref fetch may observe them at slightly different logical instants.

---

## 4. Write Path (`git push` / `receive-pack`)

1. **Trunk-Only Base Advertisement:** When a client pushes a feature branch, `gw-git` advertises only the designated trunk ref (e.g., `refs/heads/main`) and the target ref's own tip. This bounds the packfile's delta base so the resulting `L0` packfile is reusable by any reader sharing trunk history.
2. **Single-Pass Stream Validation (`gw-pack`):** Incoming pack bytes are streamed through a validator that verifies header, object framing, and trailer checksum while computing `PackId` (SHA-256), writing directly to `gw-store` without unpacking into a local repo.
3. **$O(1)$ Per-Ref CAS (`gw-meta`):** Atomically insert the new `RefVersion` referencing `PackId` and its `causal_deps` if `current_tip == prev_oid`.
4. **Async Enqueue:** Emit lightweight notifications for `gw-compactor` and `gw-derived` (completely off the critical path).

---

## 5. Read Path (`git fetch` / `upload-pack` Protocol v2)

1. **Scoped `ls-refs` (Scion lesson):** Require Git Protocol v2 and honor `ref-prefix` filters so clients never scan hundreds of thousands of ephemeral agent branches.
2. **$O(\log \Delta)$ Cover Planning (`gw-compactor` / planner):**
   - Given the client's `have` ref version(s) and `want` tip, walk the causal dependency graph and greedily select the largest non-overlapping `Cover`s (`L4` → `L1` → `L0`) spanning `(have_seq, want_seq]`.
   - Total packs returned scales as $O(\log \Delta)$ where $\Delta = \text{want\_seq} - \text{have\_seq}$.
3. **`packfile-uri` Response:** Return an empty inline packfile plus the list of content-addressed HTTP URIs (`https://cache.example.com/packs/{pack_id}`) and their SHA-256 hashes.
4. **Express Cache Delivery (`gw-cache`):**
   - Serves `GET /packs/{pack_id}` with `Cache-Control: public, max-age=31536000, immutable`.
   - Uses **singleflight** to coalesce concurrent misses for the same `PackId`.
   - Enforces **failure-domain isolation** (Scion lesson): returns `503 Retry-After` with jittered backoff when unhealthy instead of stampeding origin storage.

---

## 6. Workspace Crate Layout

| Crate | Responsibility |
| :--- | :--- |
| `gw-core` | Pure `std` domain types (`RepoId`, `Oid`, `PackId`, `RefVersion`, `Cover`), error types, and core traits (`MetaStore`, `BlobStore`, `PackPlanner`). |
| `gw-meta` | Metadata store implementations: in-memory (tests/sim), SQLite (zero-config dev), and Postgres/KV (prod). |
| `gw-store` | Immutable blob/packfile store implementations: in-memory, local filesystem, and S3-compatible object storage. |
| `gw-pack` | Streaming Git packfile validator, `L0` writer, and cover merger (will integrate `gix-pack` / `gitoxide`). |
| `gw-compactor` | Background LSM compaction scheduler (`L0` → `L1`..`L4`) and $O(\log \Delta)$ fetch cover planner. |
| `gw-git` | Git Protocol v2 (`ls-refs`, `fetch` with `packfile-uri`, `receive-pack` streaming push) state machine. |
| `gw-cache` | Express-style immutable packfile HTTP cache + optional node-local proxy with singleflight & circuit breaker. |
| `gw-derived` | Scion-inspired async recursive derived data workers (commit-graph, changed-path filters, zero-checkout index). |
| `gw-sim` | Deterministic simulation harness (seeded PRNG, fault injection, concurrent push/fetch/compaction invariant checker). |
| `gw-server` | CLI binary tying together the HTTP/Git server, cache, compactor, and dev mode. |

---

## 7. Observability & Performance Benchmarking

Performance gains must be measured continuously against a stock `git-http-backend` baseline rather than assumed:
- **Prometheus Instrumentation (Day 1):** Exposed at `GET /metrics` covering push/fetch latency histograms (`p50`/`p95`/`p99`), CAS conflicts, packfile throughput, $O(\log \Delta)$ fetch-plan pack counts, cache hit ratio, singleflight coalescing, compaction lag, and derived-data lag.
- **Reproducible Benchmark Harness:** Automated load tests comparing `graftwood-server` vs. stock Git on concurrent branch pushes (10/50/500 writers), repeated CI fetches, server CPU/RSS usage, and zero-checkout agent operations.

---

## 8. Phased Roadmap

- **Phase 0 (Current Scaffold):** Workspace crates, pure `gw-core` domain model & traits, in-memory `MetaStore` + `BlobStore`, greedy $O(\log \Delta)$ cover planner, and initial `gw-sim` invariant tests.
- **Phase 1 (MVP):** Wire `gix` packfile stream validation, HTTP Git Protocol v2 (`receive-pack` + `upload-pack` with `packfile-uri`), SQLite + Local FS backends, and `L0` → `L1` compaction. End-to-end `git push` / `git fetch` with stock `git`.
- **Phase 2 (Scale & Reliability):** Postgres + S3 backends, multi-level `L1..L4` covers, Express cache with singleflight + circuit breaker, TLA+ spec for causal consistency & GC, and continuous deterministic fault-injection fuzzing.
- **Phase 3 (Scion-Inspired Agent Features):** Async `gw-derived` workers (commit-graph + Bloom filters), partial-clone filters (`--filter=blob:none`), node-local `graftwood-cache` proxy, and read-only Zero-Checkout Agent API (`get_file`, `get_diff`, `merge_base`).
- **Phase 4 (Server-Side Mutations):** Server-side fast-forward / merge queue API producing `L0` packfiles directly on the server.
