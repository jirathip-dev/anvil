# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security

- Require the repo's owner token to weaken branch protection over REST. Anyone who could reach the port could
  `PATCH /api/v1/repos/{repo}/protection` to unprotect `main` or drop the required checks, then push or merge past them.
  Dropping a branch pattern or a required check, or turning `reject_co_authored_by` off, now needs an
  `X-Anvil-Owner-Token` header and is `403` without it. **A repo without an owner token can only be weakened with
  `anvil repos protect` on the forge host**, which works as before. Adding protection stays open (#91).
- Refuse requests with a foreign `Host` and writes from a foreign `Origin` with `403` on every route except `/mcp`. Any
  web page the owner opened could merge a pull request, or read and write the whole forge through DNS rebinding.
  `POST .../merge` now needs `Content-Type: application/json` (`{}` is enough). **If you open anvil under a name other
  than loopback or its bound address** (a tailnet name, a `tailscale serve` proxy, a UI dev server), start it with
  `--allowed-host HOST[:PORT]`; `anvil timer install` takes the same flag (#82).
- Refuse a webhook `url` that is not `http://` or `https://` with a host, or that contains whitespace or control
  characters (`400` over REST). Any string was stored and handed to `curl`, so `file://` or `gopher://` URLs and `curl`
  options such as `-o` could run on every event. `curl` now also gets `--proto =http,https` and `--` before the URL.
  Webhooks already stored with such a URL stay listed but are no longer delivered; remove them with
  `anvil webhook rm <id>` (#66).
- Ignore `refs/replace/*` in every git process anvil starts, so a pushed replace ref can no longer fake a PR diff, hide
  an AI trailer or get a secret past the mirror leak scan. The `pre-receive` hook now lets a push create or update only
  branches and tags; other refs can still be deleted. `anvil serve` installs the new hook at start; without a restart,
  run `anvil repos protect --all` (#108).
- Refuse option and command injection through mirror remotes and branch names. A mirror remote must now be an `https`,
  `http`, `ssh` or `file` URL, `[user@]host:path` or a local path, with no whitespace: `--receive-pack=<cmd>` and
  `ext::<cmd>` could run a command as the forge's user, over REST and MCP too. `git://` and other transports are
  refused. Creating a repo, opening, diffing or merging a PR and mirroring refuse a branch name that starts with `-` or
  is a revision expression such as `main^{tree}` (#63).
- Match protected branches in any letter case. On a case-insensitive filesystem (the macOS default) a push to
  `refs/heads/MAIN` or `refs/HEADS/main` could rewrite or delete `main` without the owner token. The hook now also
  refuses a branch that differs only by case from an existing one, or that the filesystem opens as the same file (such
  as `main` with a zero-width character on HFS+), and a PR into `Main` or `MASTER` needs `allow_main`.
  **After upgrading, run `anvil repos protect --all`** (or restart `anvil serve`) to give existing repos the new hook
  (#106).
- Require the exact repo name everywhere. On a case-insensitive filesystem (the macOS default), `DEMO` reached the repo
  `demo` with default protection, so a PR could merge without its required checks and creating `DEMO` reset `demo`'s
  hook. Another spelling is now `404` over REST and git, and a new repo name must differ from existing ones by more than
  case. Issue, PR and check calls for a repo that is not in the forge dir are refused too (#107).

### Fixed

- List branches with one git command for all ahead and behind counts instead of one per branch, so
  `GET /api/v1/repos/{repo}/branches` no longer takes seconds on a repo with hundreds of branches. The response is the
  same. Git older than 2.41 still counts branch by branch (#139).
- Resolve a check's SHA to the full commit, and refuse a check for an unknown repo or commit (`404`), a malformed SHA or a
  `state` other than `pending`, `pass` or `fail` (`400`), over REST and MCP. A short or uppercase SHA, or a state such as
  `success`, was stored but never counted, so the merge reported the check as missing. Checks stored that way before still
  do not count; post them again (#83).
- Retry a `ci`, `nightly` or `release` run that failed only because GitHub never gave a job a runner: after 15, 30, 60
  and 120 minutes, on the same commit. Real failures, cancelled runs and pull request runs are not retried (#110).
- Keep GitHub's Latest release on the newest `build-<sha7>` of `main` when the release of an older commit is re-run. It
  went back to the older build, which the README's install command then downloaded (#110).
- Serialize issue and PR creation and issue edits across processes sharing one database. Concurrent `anvil serve`, CLI
  and MCP writers could give an issue and a PR the same number, mixing their comments, fail with `UNIQUE constraint
  failed`, or overwrite each other's issue edits (#65).
- Tick `/api/v1/stream` for an MCP call over HTTP only when the tool writes and succeeds. Every `tools/call` sent a
  tick, so an agent that only listed issues made each open UI reload (#67).
- Clone and fetch repos with many branches over Smart HTTP. Git gzips a large negotiation request, and anvil dropped the
  `Content-Encoding` header, so the client failed with `the remote end hung up unexpectedly`. `Git-Protocol` is now
  passed on too, so clients get protocol v2, and a large request body can no longer deadlock with git's output (#64).
- Refuse an issue `state` other than `open` or `closed`, a blank issue `title`, and a new issue in a repo that does not
  exist (`404` over REST), so an issue cannot silently disappear. Issues already stored with another state stay
  readable and can be set to `open` or `closed` (#109).
- Merge pull requests inside the bare repo instead of a full clone and checkout, so a merge or a conflict answers in
  about a second on a large repo. Conflict errors name the files. A pushed `refs/replace/*` ref cannot change what
  lands. Needs Git 2.41 or newer (#105).
- Land an approved snapshot when earlier promotions were squashed onto `main`, joining both histories with the tested
  tree. Work that exists only on `main` is refused by name, and guard refusals now say what to do (#100).

### Added

- `GET /api/v1/prs/failing` lists every open, non-draft PR in any repo with a failed check on its newest commit, newest
  first, so a client needs one request instead of one per repo and commit. A repo that cannot be read fails the request by
  name. `features` in `/api/v1/health` lists it as `failing_prs` (#149).
- Gzip the web UI's files and large JSON answers for clients that accept it, so the first load is quick on a phone: the
  1.8 MB `anvil_web_bg.wasm` is sent as 0.7 MB. Each content is compressed once with the system `gzip` and kept in memory;
  `/git/` answers are unchanged (#141).
- `POST /api/v1/repos/{repo}/import` imports issues, pull requests and comments from another forge in one transaction, with
  their original numbers, states, labels and timestamps. `skip_existing` makes a repeated import safe. The body may be up to
  128 MiB; `--import-limit-mb` on `anvil serve` and `anvil timer install` changes that (#129).
- `GET /api/v1/repos/{repo}/raw/{ref}/{path}` returns a file's bytes (up to 16 MiB, else `413`), so clients can draw
  PNG, JPEG, GIF and WebP images. Responses are sandboxed, so an SVG cannot run script on the forge's origin.
  `/api/v1/health` now has `features`, which lists `raw` (#102).
- `features` in `/api/v1/health` lists everything the server supports: `repos`, `issues`, `prs`, `checks`, `events`,
  `stream`, `browse`, `protection` and `stats` as well as `raw`. Apps can show browsing at once instead of probing the slow
  branches route first (#140).
- Close and reopen pull requests: `"state"` in `PATCH /api/v1/repos/{repo}/prs/{n}` and in the `anvil_pr_update` MCP
  tool, plus `anvil pr close` and `anvil pr reopen`. A merged PR can be neither closed nor reopened (#89).
- One open PR per head and base branch: creating or reopening a second one is `409 Conflict`, and a merge closes any
  duplicate that is still open (#89).
- The macOS binary of `build-<sha7>` and `v0.x.y` releases is signed with a Developer ID certificate (hardened runtime,
  identifier `anvil`) and notarized, before `SHA256SUMS` is made. `build-staging-<sha7>` prereleases stay unsigned
  (#103).
- Milestone releases: a `v0.x.y` tag on `main` publishes a release with that version's changelog section as its notes,
  and the newest one is GitHub's Latest. `build-<sha7>` releases continue, and `anvil self-update` still follows them
  (#96).
- Add `merge-reviewed` to pin automated merges to a checked commit under the PR lock (#84).
- Guard opt-in main promotions with local approval of a tested staging snapshot and its production base (#79).

- Draft pull requests: `draft` column on `prs` (migrated automatically), `"draft"` in all PR responses and in
  `POST`/`PATCH` `/api/v1/repos/{repo}/prs`, `anvil_pr_create`/`anvil_pr_update` MCP tools, `anvil pr create --draft`
  and `anvil pr edit --draft|--ready`, and `409 Conflict` merge refusal while a PR is draft (#48).
- Per-repo `reject_co_authored_by` protection setting (`anvil repos protect --reject-co-authored-by`,
  `PATCH /api/v1/repos/{repo}/protection`) rejecting pushes and PR merges containing AI `Co-Authored-By:` trailers
  (Claude, Codex, Copilot, Antigravity, Anthropic, OpenAI, Gemini), plus a startup warning in `anvil serve` when
  `CommitIdentity::from_host()` falls back to `anvil <anvil@local>` (#37).
- Editing a PR's title or body: `PATCH /api/v1/repos/{repo}/prs/{n}`, `anvil pr edit` and the `anvil_pr_update`
  MCP tool (#25).
- A README, logo, `CONTRIBUTING.md`, `SECURITY.md`, this changelog and focused docs for the commands, the HTTP
  API and the MCP tools (#17).

### Changed

- Enforce the strict Rust and TypeScript comment policy in source and tests.
  Preserve CLI help and share the Git pipe reader used by browse and search. See [API contracts](docs/public-contracts.md).

- `pr merge` squashes feature branches into one commit titled `<title> (#<issue>)` with AI `Co-Authored-By:`
  trailers stripped, keeps `--no-ff` merges for `staging`/`main` promotions, and commits as the host's git
  identity (`ANVIL_COMMIT_NAME`/`ANVIL_COMMIT_EMAIL` override it) instead of `anvil <anvil@local>` (#20).
- anvil is now dual-licensed `MIT OR Apache-2.0`, and the crates name their repository (#17).

### Removed

- The one-shot `anvil import-drover` CLI subcommand and its Drover v1 SQLite importer (`import_from_drover_v1`,
  `ImportSummary`) (#57).

## [0.1.0]

The first version: a headless local git forge in one binary.

### Added

- Bare repositories under a forge dir, served over Git Smart HTTP.
- Issues, comments, pull requests, commit checks and an event log in one SQLite file, with an import from drover
  v1's state file.
- A REST API under `/api/v1`, a server-sent event stream and HMAC-SHA256-signed webhooks.
- An MCP server with 14 tools over stdio and Streamable HTTP, with per-agent Bearer keys.
- A read-only browse API for branches, trees, blobs, commits and compares, and `--ui-dir` to serve anvil-ui (#3, #6).
- Branch protection: a generated `pre-receive` hook that refuses force-pushes, deletions and direct pushes to
  protected branches, an owner token for promotions, and required checks on merge (#9, #10).
- Mirroring a branch to an external remote behind a secret-leak scan.
- GitHub release builds, `anvil self-update` with an optional anvil-ui sync, and `anvil timer install|status` for
  the `dev.anvil.serve` user job (#7, #8, #15).
