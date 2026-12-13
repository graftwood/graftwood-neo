---
name: graftwood-neo
description: Work with Graftwood Neo, an agent-scale Git-compatible VCS backend (Pando + Scion). Use when reading/diffing repositories without cloning (Zero-Checkout Agent APIs), submitting server-side commits or 3-way merges, configuring Git Protocol v2 packfile-uri or partial clones, or operating graftwood-server and graftwood-cache.
---

# Graftwood Neo Agent Skill

Graftwood Neo is an agent-scale, Git Protocol v2 compatible backend that combines **OpenAI Pando's** per-ref causal storage + `packfile-uri` LSM covers with **Anthropic Scion's** zero-checkout APIs, async derived data, and server-side mutations.

## When to Prefer Zero-Checkout APIs Over `git clone`

When inspecting or editing a repository hosted on `graftwood-server` (default `http://127.0.0.1:8080`), **prefer the HTTP Zero-Checkout APIs** instead of cloning the full repo:

1. **List directory entries:** `GET /api/v1/repos/{repo}/tree/{rev}[/{path}]`
2. **Read a file:** `GET /api/v1/repos/{repo}/blob/{rev}/{path}`
3. **Diff two commits or branches:** `GET /api/v1/repos/{repo}/diff/{base}/{head}`
4. **Find merge-base:** `GET /api/v1/repos/{repo}/merge-base/{a}/{b}`
5. **Submit edits without cloning:** `POST /api/v1/repos/{repo}/commits`
6. **Merge a branch server-side:** `POST /api/v1/repos/{repo}/merge`
7. **Sync with an upstream GitHub repo:** `POST /api/v1/repos/{repo}/upstream`, `/sync/pull`, `/sync/push`, and `POST /webhooks/github/{repo}`

See [references/api.md](references/api.md) for full request/response schemas and `curl` examples.

## Fast Git CLI Workflows (When a Local Working Tree Is Needed)

Always enable **Git Protocol v2** and **`packfile-uri`** (plus `--filter=blob:none --sparse` for large monorepos):

```bash
# Fast clone using immutable packfile-uri covers
git -c protocol.version=2 -c fetch.uriprotocols=http,https \
  clone http://127.0.0.1:8080/myrepo.git

# Ultra-fast sparse partial clone (zero blobs downloaded until checkout)
git -c protocol.version=2 clone --filter=blob:none --sparse \
  http://127.0.0.1:8080/myrepo.git
cd myrepo
git sparse-checkout set src/my-service
```

## Server-Side Commits & Conflict Handling

- Use `POST /api/v1/repos/{repo}/commits` to land non-overlapping file edits directly onto `refs/heads/main` or an agent branch. The server automatically retries per-ref CAS if another agent commits concurrently.
- Use `POST /api/v1/repos/{repo}/merge` with `"strategy": "merge"` or `"squash"` to land a feature branch.
  - On `200 OK`, the commit is immediately readable by standard `git pull`.
  - On `409 Conflict`, inspect the JSON `conflicts` array (list of conflicting file paths), read both sides via `GET /blob/{rev}/{path}`, and submit a resolved commit.

## Running Services & Monitoring

```bash
# Start persistent server with Prometheus metrics at /metrics
graftwood-server --listen 127.0.0.1:8080 --data-dir ./graftwood-data

# Start node-local shared packfile cache proxy on CI / agent hosts
graftwood-cache --mode node-proxy --listen 127.0.0.1:8081 --origin-dir ./graftwood-data/packs
```

Key Prometheus metrics at `GET /metrics`:
- `gw_push_duration_ms`, `gw_pushes_total`, `gw_cas_conflicts_total`
- `gw_fetch_plan_pack_count`, `gw_pack_serve_duration_ms`
- `gw_cache_hits_total`, `gw_cache_singleflight_coalesced_total`, `gw_cache_circuit_breaker_open`
- `gw_agent_api_duration_ms`, `gw_server_commits_total`, `gw_server_merges_total`, `gw_server_merge_conflicts_total`
