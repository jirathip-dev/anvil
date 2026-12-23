# <img src="assets/logo/anvil.svg" width="48" height="48" alt=""> anvil

**A git forge that lives on your own machine: bare repos, issues, pull requests and checks in one small binary, with an API and an MCP server for your agents.**

anvil is a headless local git forge. It hosts bare repositories over Git Smart HTTP and keeps issues, pull
requests, comments and commit checks in one SQLite file. Branch protection runs inside git itself, so nothing
lands on `main` or `staging` without a pull request whose required checks passed. A CLI, a REST API with a live
event stream, webhooks and an MCP server all drive the same core; when you are ready to share, anvil mirrors a
branch to a public remote after a secret-leak scan.

> **0.x:** the CLI, API and MCP tools may break between minors. anvil is developed on a local anvil (with
> [drover](https://github.com/jirathip-dev/drover) running the agents) and mirrored to
> [GitHub](https://github.com/jirathip-dev/anvil), which carries the releases. Platforms: macOS (Apple silicon)
> and Linux (x86_64). Related tools: [shed](https://github.com/jirathip-dev/shed),
> [anvil-ui](https://github.com/jirathip-dev/anvil-ui) (the web UI for anvil),
> [drover](https://github.com/jirathip-dev/drover), [drover-ui](https://github.com/jirathip-dev/drover-ui) and
> [gatekeeper](https://github.com/jirathip-dev/gatekeeper).

## Why anvil

- **Your forge, on your machine.** Repos are plain bare git directories under `~/forge`; everything else is one
  SQLite file. No account, no cloud, no container: `anvil serve` and you are up.
- **Built for agents.** Fourteen [MCP tools](docs/mcp.md) (stdio or Streamable HTTP with per-agent keys) let an
  agent file issues, open pull requests, record checks and merge, with every action logged under its own name.
- **Protection that git enforces.** A generated `pre-receive` hook refuses force-pushes, deletions and direct
  pushes to protected branches over every transport; a merge also needs every required check (for example
  `gatekeeper`) to pass on the pull request's live head.
- **Safe to publish.** `anvil mirror` pushes a branch to GitHub or anywhere else, and refuses when the branch holds
  something that looks like a token or a private key.
- **Everything is an API.** A typed [`/api/v1`](docs/api.md) with a server-sent event stream, signed webhooks
  and a read-only browse API for trees, blobs, commits and compares; [anvil-ui](https://github.com/jirathip-dev/anvil-ui)
  is a client of it.
- **Keeps itself current.** `anvil self-update` installs the newest build after checking its `SHA256SUMS`, and
  restarts the background service; it can sync the web UI at the same time.

## Goals

- One small, fast forge for one owner and their agents: repos, issues, pull requests, checks, merges.
- Rules enforced where they cannot be skipped: in the repository's own hooks and in the merge itself.
- The same core behind the CLI, the API and MCP, so every client sees the same state.

## Non-goals

- No multi-tenant hosting, user accounts or permissions model beyond agent keys and an owner token.
- No CI runner: checks are recorded by whatever runs them (gatekeeper, a script, an agent).
- No built-in UI in the binary: [anvil-ui](https://github.com/jirathip-dev/anvil-ui) is served from a directory.
- No Windows.

## Install

The recommended install is a [GitHub Release](https://github.com/jirathip-dev/anvil/releases) binary, checked
against the release's `SHA256SUMS` and then kept current by `anvil self-update`. There are two kinds:

- **`v0.x.y`: a milestone.** Its notes are that version's section of the [changelog](CHANGELOG.md), so read them for
  what changed and what may break. The newest one is GitHub's Latest release, which the commands below download;
  until the first milestone, Latest is the newest `build-<sha7>`.
- **`build-<sha7>`: every promotion to `main`**, named by its commit. `anvil self-update` follows these, not the
  milestones, so it also moves a milestone install to the newest build. `build-staging-<sha7>` prereleases come from
  `staging`.

Each release carries `anvil-aarch64-apple-darwin`, `anvil-x86_64-unknown-linux-gnu` and `SHA256SUMS`. The macOS binary
of a milestone or a `main` build is signed with a Developer ID certificate and notarized; `build-staging-<sha7>`
prereleases are not. [Check a signature](docs/commands.md#macos-signature).

```sh
gh release download --repo jirathip-dev/anvil --pattern 'anvil-aarch64-apple-darwin' --pattern SHA256SUMS
shasum -a 256 -c --ignore-missing SHA256SUMS
install -m 755 anvil-aarch64-apple-darwin ~/.local/bin/anvil
anvil timer install          # run `anvil serve` as a user job (launchd or systemd) on 127.0.0.1:7781
anvil self-update            # later: fetch, check and swap in the newest build, then restart the job
```

Or build from source with the Rust toolchain pinned in `rust-toolchain.toml`:

```sh
cargo install --locked --path crates/cli
```

## A short tour

```sh
anvil repos create demo                                   # a bare repo at ~/forge/demo.git
git remote add origin http://127.0.0.1:7781/git/demo.git  # Git Smart HTTP
git push -u origin main                                   # seeding a fresh repo is allowed
anvil issues new demo --title "Parse dates in UTC" --label bug
git push origin feature/utc                               # feature branches push freely
anvil pr create --repo demo --head feature/utc --base main --title "Parse dates in UTC" --body "Fixes #1"
anvil repos protect demo --require-check gatekeeper       # merges now need a passing gatekeeper check
curl -s -X POST http://127.0.0.1:7781/api/v1/repos/demo/checks/<head-sha> \
  -H 'Content-Type: application/json' -d '{"name":"gatekeeper","state":"pass"}'
anvil pr merge demo 1 --allow-main                        # main and master need --allow-main
anvil mirror demo https://github.com/example/demo.git     # leak-scanned push to a public remote
anvil key create my-agent                                 # a Bearer key for MCP over HTTP
```

Every command: [docs/commands.md](docs/commands.md). Everything else: [docs/README.md](docs/README.md).

## Contributing

Issues are welcome; pull requests are by invitation ([CONTRIBUTING.md](CONTRIBUTING.md)). Security reports:
[SECURITY.md](SECURITY.md). Changes: [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your
option (`MIT OR Apache-2.0`).

### Guarded staging snapshots

Opt in only on a trusted local forge with protected main and staging. Reinstall the current
pre-receive hook via `anvil repos protect` preserving all settings and requiring `drover/checks`.
Keep filesystem access to the bare repo and CLI restricted to the trusted operator and service.
Create `promotion.json` in the bare repo with the same policy used by Drover, for example
`{"github":"org/demo","ci":["ci.yml"],"nightly":[]}` for CI with no substantive nightly.
The file enables the guard immediately. Only main is supported. A guarded master is blocked.

Use `drover promote demo --prepare HEAD_SHA` and open a PR from `promotion/HEAD_SHA` into main.
Inspect the diff, runs and full SHAs. After explicit owner approval and passing checks, run
`anvil pr merge demo NUMBER --allow-main --approve-head HEAD_SHA --approve-base MAIN_SHA`.
Drover's local promotion-ready.json expires after ten minutes. Prepare again after expiry or a
policy or main change. Moving staging forward is fine. The merge preserves both parents and
must reproduce the tested tree. When main was squashed from staging and a normal merge conflicts, Anvil
joins both histories with a merge commit carrying the tested tree, so later promotions merge cleanly.
Before joining them it refuses, naming the commits, if main has work the snapshot is not known to include, such as
a hotfix or a rollback: merge main into staging, then prepare that commit. A normal merge that already gives the
tested tree skips this check. When that happens after a rollback on main, full or partial, the promotion brings the
undone work back without a warning, for example after rolling back only the last of several squashed releases that
touched different files. To keep work undone on main out of the next release, revert it on staging too: merging main
into staging may not remove it.
Generic API merges and token pushes cannot approve a release.
No files need to be installed for existing unguarded repos.
