# Anvil Architecture Docs

- `crates/core`: `AnvilStore` (SQLite WAL), bare git operations & leak-checked mirroring (`git.rs`), read-only git browsing (`browse.rs`), HMAC-SHA256 webhooks (`webhook.rs`), `AnvilService` facade.
- Branch protection (`protect.rs`): generated per-repo `pre-receive` hook (rejects force-push/deletion/direct pushes on protected branches; bypass only via `ANVIL_INTERNAL_MERGE=1` from `merge_pr` or the owner token; pre-existing hooks are chained as `pre-receive.chained`), plus `require_checks` verified on the PR's live head SHA in `merge_pr`. Configure with `anvil repos protect` / `PATCH /api/v1/repos/{repo}/protection`; backfill with `anvil repos protect --all`.
- `crates/server`: Typed `/api/v1` + SSE, read-only git browse (`/api/v1/repos/{repo}/branches|tree|blob|commits|commit|compare`), optional `--ui-dir` SPA serving with `index.html` fallback, Git Smart HTTP (`/git/{repo}.git/...`), and JSON-RPC 2.0 MCP (stdio + Bearer Streamable HTTP `/mcp`).
- `crates/cli`: Single `anvil` binary for ops, import, mirroring, serving, and MCP.
- Releases: `.github/workflows/release.yml` publishes `build-<sha7>` (main) and the prerelease `build-staging-<sha7>` (staging), each with `anvil-<target>` binaries and `SHA256SUMS`; `ci.yml` runs fmt, clippy and tests on macOS and Linux.
- `anvil self-update` (`crates/cli/src/update.rs`): downloads the channel's newest release with `gh` to `anvil.new`, checks `SHA256SUMS` and `anvil.new --version`, renames it over the live binary (keeping `anvil.old`) and restarts `dev.anvil.serve`; `--ui-dir` also syncs the `anvil-ui-dist.tar.gz` release asset of `anvil-ui` into that directory.
- `anvil timer install` / `status` (`crates/cli/src/timer.rs`): the `dev.anvil.serve` launchd/systemd job via `farrier-service`.
