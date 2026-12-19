# Anvil Architecture Docs

- `crates/core`: `AnvilStore` (SQLite WAL), bare git operations & leak-checked mirroring (`git.rs`), read-only git browsing (`browse.rs`), HMAC-SHA256 webhooks (`webhook.rs`), `AnvilService` facade.
- `crates/server`: Typed `/api/v1` + SSE, read-only git browse (`/api/v1/repos/{repo}/branches|tree|blob|commits|commit|compare`), optional `--ui-dir` SPA serving with `index.html` fallback, Git Smart HTTP (`/git/{repo}.git/...`), and JSON-RPC 2.0 MCP (stdio + Bearer Streamable HTTP `/mcp`).
- `crates/cli`: Single `anvil` binary for ops, import, mirroring, serving, and MCP.
- Releases: `.github/workflows/release.yml` publishes `build-<sha7>` (main) and the prerelease `build-staging-<sha7>` (staging), each with `anvil-<target>` binaries and `SHA256SUMS`; `ci.yml` runs fmt, clippy and tests on macOS and Linux.
- `anvil self-update` (`crates/cli/src/update.rs`): downloads the channel's newest release with `gh` to `anvil.new`, checks `SHA256SUMS` and `anvil.new --version`, renames it over the live binary (keeping `anvil.old`) and restarts `dev.anvil.serve`; `--ui-dir` also syncs the `anvil-ui-dist.tar.gz` release asset of `anvil-ui` into that directory.
- `anvil timer install` / `status` (`crates/cli/src/timer.rs`): the `dev.anvil.serve` launchd/systemd job via `farrier-service`.
