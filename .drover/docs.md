# Anvil Architecture Docs

- `crates/core`: `AnvilStore` (SQLite WAL), bare git operations & leak-checked mirroring (`git.rs`), HMAC-SHA256 webhooks (`webhook.rs`), `AnvilService` facade.
- `crates/server`: Typed `/api/v1` + SSE, Git Smart HTTP (`/git/{repo}.git/...`), and JSON-RPC 2.0 MCP (stdio + Bearer Streamable HTTP `/mcp`).
- `crates/cli`: Single `anvil` binary for ops, import, mirroring, serving, and MCP.
