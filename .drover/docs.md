# Anvil Architecture Docs

- `crates/core`: `AnvilStore` (SQLite WAL), bare git operations & leak-checked mirroring (`git.rs`), HMAC-SHA256 webhooks (`webhook.rs`), `AnvilService` facade.
- Branch protection (`protect.rs`): generated per-repo `pre-receive` hook (rejects force-push/deletion/direct pushes on protected branches; bypass only via `ANVIL_INTERNAL_MERGE=1` from `merge_pr` or the owner token; pre-existing hooks are chained as `pre-receive.chained`), plus `require_checks` verified on the PR's live head SHA in `merge_pr`. Configure with `anvil repos protect` / `PATCH /api/v1/repos/{repo}/protection`; backfill with `anvil repos protect --all`.
- `crates/server`: Typed `/api/v1` + SSE, Git Smart HTTP (`/git/{repo}.git/...`), and JSON-RPC 2.0 MCP (stdio + Bearer Streamable HTTP `/mcp`).
- `crates/cli`: Single `anvil` binary for ops, import, mirroring, serving, and MCP.
