# Graftwood Neo

An open-source, agent-scale, Git-compatible version control backend in Rust—modeled on **OpenAI Pando** with operational lessons from **Anthropic Scion**.

## Highlights
- **Git Protocol v2 Compatible:** Works with standard `git` clients via `packfile-uri` and streaming `receive-pack`.
- **Per-Ref Causal Consistency:** Zero global repository locks—concurrent pushes to unrelated branches never contend.
- **Immutable `L0` Packfiles & LSM Covers:** Stream-validated pushes compacted asynchronously into $O(\log \Delta)$ fetch covers.
- **Scion-Inspired Additions:** Async recursive derived data workers, failure-isolated singleflight caches, scoped ref visibility, and planned zero-checkout agent APIs.
- **Deterministic Simulation:** Core state transitions verified with seeded concurrency/fault simulation (`gw-sim`).

## Architecture
See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design specification, data model, and phased roadmap.

## Quick Start

```bash
cargo test --workspace
```
