# Anvil Architecture Docs

- `crates/core`: `AnvilStore` (SQLite WAL), bare git operations & leak-checked mirroring (`git.rs`), read-only git browsing (`browse.rs`), HMAC-SHA256 webhooks (`webhook.rs`), `AnvilService` facade.
- `crates/server`: Typed `/api/v1` + SSE, read-only git browse (`/api/v1/repos/{repo}/branches|tree|blob|commits|commit|compare`), optional `--ui-dir` SPA serving with `index.html` fallback, Git Smart HTTP (`/git/{repo}.git/...`), and JSON-RPC 2.0 MCP (stdio + Bearer Streamable HTTP `/mcp`).
- `crates/cli`: Single `anvil` binary for ops, import, mirroring, serving, and MCP.
