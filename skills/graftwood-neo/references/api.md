# Graftwood Neo HTTP API Reference

Base URL: `BASE=http://127.0.0.1:8080` (replace `myrepo` with your repository name; `{rev}`, `{base}`, `{head}` accept either a branch name like `main` or a full 40-char commit OID).

## Zero-Checkout Read APIs

### List Tree
```bash
curl -fsS "$BASE/api/v1/repos/myrepo/tree/main"
curl -fsS "$BASE/api/v1/repos/myrepo/tree/main/src"
```

### Read File Blob
```bash
curl -fsS "$BASE/api/v1/repos/myrepo/blob/main/src/lib.rs"
```

### Diff Two Revisions
```bash
curl -fsS "$BASE/api/v1/repos/myrepo/diff/main/agent-branch"
```

### Merge-Base
```bash
curl -fsS "$BASE/api/v1/repos/myrepo/merge-base/main/agent-branch"
```

## Server-Side Mutation APIs

### Submit Zero-Clone Commit
```bash
curl -fsS -X POST "$BASE/api/v1/repos/myrepo/commits" \
  -H "Content-Type: application/json" \
  -d '{
    "ref_name": "refs/heads/main",
    "author": "agent-1",
    "email": "agent-1@example.com",
    "message": "Update config and remove obsolete file",
    "updates": {
      "src/config.rs": "pub const TIMEOUT_MS: u64 = 5000;\n"
    },
    "deletes": ["old_notes.txt"]
  }'
```

### Server-Side 3-Way Merge
```bash
curl -fsS -X POST "$BASE/api/v1/repos/myrepo/merge" \
  -H "Content-Type: application/json" \
  -d '{
    "source": "agent/task-42",
    "target": "refs/heads/main",
    "strategy": "merge",
    "author": "merge-bot",
    "message": "Merge agent/task-42 into main"
  }'
```

On overlapping edits, returns `HTTP 409 Conflict`:
```json
{
  "error": "merge_conflict",
  "conflicts": ["README.md"]
}
```
