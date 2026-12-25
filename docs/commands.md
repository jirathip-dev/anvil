# Commands

`anvil` is one binary: the CLI, the server and the MCP server. Every command takes these global flags:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--forge-dir <DIR>` | `~/forge` | Where the bare repos (`<name>.git`) live |
| `--db <FILE>` | `~/.local/state/anvil/anvil.db` | The SQLite file holding issues, PRs, checks, events, keys |
| `--json` | off | JSON output for list commands (`repos ls`, `issues ls`, `prs ls`, `timer status`) |

Commands that change state print the new record as JSON and log an event with the actor `cli`.

## Repositories

```sh
anvil repos ls
anvil repos create <name> [--default-branch main]
anvil repos protect <repo>                                  # show the current settings
anvil repos protect <repo> --branch main --branch 'release/*'   # replace the protected list
anvil repos protect <repo> --no-protected-branches
anvil repos protect <repo> --require-check gatekeeper       # replace the required checks
anvil repos protect <repo> --no-required-checks
anvil repos protect <repo> --reject-co-authored-by          # reject pushes/merges with AI Co-Authored-By trailers
anvil repos protect <repo> --no-reject-co-authored-by
anvil repos protect <repo> --rotate-owner-token             # print a new owner token once
anvil repos protect --all                                   # install or refresh the hook on every repo
```

A new repo is created bare under the forge dir with `http.receivepack` on and the protection hook installed.
With no settings of its own, a repo protects `main`, `master` and `staging`. See
[Branch protection](#branch-protection) below.

## Issues

```sh
anvil issues ls <repo> [--all]                 # open issues; --all includes closed
anvil issues get <repo> <number>               # the issue and its comments
anvil issues new <repo> --title T [--body B] [--label L]...
anvil issues comment <repo> <number> <body>
anvil issues close <repo> <number>
```

## Pull requests

`anvil prs` and `anvil pr` are the same command.

```sh
anvil pr ls <repo> [--all]
anvil pr create --repo <repo> --head <branch> --base <branch> --title T [--body B] [--issue N] [--draft]
anvil pr edit <repo> <number> [--title T] [--body B | --body-file PATH] [--draft | --ready]
anvil pr close <repo> <number>                 # close without merging
anvil pr reopen <repo> <number>                # reopen a closed PR
anvil pr diff <repo> <number>                  # unified diff base...head
anvil pr merge <repo> <number> [--allow-main]
```

- `create` takes the repo as a positional argument or as `--repo`. With no `--issue`, the PR links the first
  issue its body names with a closing keyword (`Fixes #N`, `Closes #N`, `Resolves #N` and their forms) that
  exists in the repo. Pass `--draft` to open the PR as a draft. A second PR for the same `--head` and `--base` is refused
  while the first is open.
- `edit` updates the title, body, and/or draft state (`--draft` / `--ready`) on an open PR; give at least one.
  `--body-file -` reads the body from stdin.
- `close` closes an open PR without merging it, and `reopen` opens it again unless another PR with the same head and base
  is open. A merged PR can be neither closed nor reopened.
- `merge` merges inside the bare repo, with no clone or checkout (Git 2.41 or newer), and pushes the result to the base
  branch through its hooks:
  - a feature head (anything but `staging`, `main` or `master`) is squashed into one commit titled
    `<title> (#<issue>)`, or `(#<pr>)` with no linked issue; its body lists the squashed commits, with AI
    `Co-Authored-By:` trailers (Claude, Codex, Copilot, Antigravity, Anthropic, OpenAI, Gemini) removed;
  - a `staging`, `main` or `master` head (a promotion) gets a `--no-ff` merge commit, so the base keeps its full
    history;
  - an approved snapshot (`--approve-head` and `--approve-base`, see the README) gets a merge commit with exactly the
    tested tree, even when earlier promotions were squashed onto `main` and a normal merge would conflict;
  - commits are written as `ANVIL_COMMIT_NAME` / `ANVIL_COMMIT_EMAIL`, else the host's global git `user.name` /
    `user.email`, else `anvil <anvil@local>` (with a warning logged at `anvil serve` startup when the fallback is used).

  Other open PRs with the same head and base are closed after the merge.

  It refuses:
  - a draft PR (mark it ready with `anvil pr edit <repo> <number> --ready` first);
  - a base of `main` or `master` without `--allow-main`;
  - when a required check is not `pass` on the PR's live head commit;
  - when `reject_co_authored_by` is enabled on the repo and any unmerged commit carries an AI `Co-Authored-By:` trailer;
  - when the head branch moved after the checks were read (retry the merge);
  - a snapshot when `main` has work it is not known to include, naming those commits (merge `main` into `staging`, then
    prepare the new commit; revert work on `staging` too if it was undone on `main` and must stay out).

## Branch protection

Protection lives in each bare repo's `hooks/pre-receive`, a POSIX shell script anvil writes, so it covers local
filesystem pushes and Git Smart HTTP alike. On a protected branch it:

- always refuses deletion and force-pushes (non-fast-forward updates);
- refuses direct pushes, except anvil's own merge (`anvil pr merge`) or a push carrying the repo's owner token;
- refuses creating the branch by direct push, except while the repo has no branches yet (so a fresh repo can be
  seeded) or with the owner token.

Branch names and patterns match in any letter case, because `main` and `MAIN` are the same file on a case-insensitive
filesystem such as the macOS default. On every branch, protected or not, the hook refuses a push whose name differs only
by case from an existing branch, even with the owner token. To rename `Foo` to `foo`, delete `Foo` in one push and
create `foo` in the next. The same goes for any other spelling the forge's filesystem opens as an existing branch, such
as `É` for `é`, and for names that differ only by zero-width characters, which HFS+ ignores. A name git
does not allow, such as one containing `..`, is refused before the hook writes to disk. After upgrading anvil,
`anvil repos protect --all` gives existing repos the current hook.

A repo that already has two such branches, say `main` and `Main`, refuses pushes and merges to both. Remove the extra one
on the forge host. Pack the refs first, or on macOS the delete can take `main` with it:

```sh
git --git-dir ~/forge/<repo>.git pack-refs --all
git --git-dir ~/forge/<repo>.git update-ref -d refs/heads/Main
```

When `--reject-co-authored-by` is enabled on a repo, the hook also rejects any branch push introducing a commit with an
AI `Co-Authored-By:` trailer (Claude, Codex, Copilot, Antigravity, Anthropic, OpenAI, Gemini), and `anvil pr merge`
refuses PRs whose commits carry one.

On every repo, protected branches or not, the hook lets a push create or update only branches (`refs/heads/*`) and tags
(`refs/tags/*`). Other refs, such as `refs/notes/*` or `refs/pull/*`, can only be deleted, so import a repo with
`git push --all` and `git push --tags`, not `git push --mirror`. This keeps out `refs/replace/*`, which would make git
show a different commit than the one that gets merged; anvil also ignores any that a repo already holds. List them with
`git for-each-ref refs/replace` and remove one with `git push origin :refs/replace/<sha>`.

Other pushes to feature branches pass, unless `reject_co_authored_by` is on and finds a trailer. A `pre-receive` hook
that was there before anvil's is kept as `pre-receive.chained` and runs after anvil's checks pass. `anvil serve`
reinstalls the hook on every repo at start.

The owner token is for promotions and hotfixes. Only its sha256 is stored; give it on a push as either:

```sh
git push -o anvil-owner-token=<token> origin staging:main     # local and Smart HTTP
ANVIL_OWNER_TOKEN=<token> git push origin staging:main        # local filesystem remotes
```

`anvil repos protect` writes the settings directly and never asks for the token. Weakening protection over the REST API
[needs it](api.md#repositories-and-protection).

Required checks (`--require-check`) are read from the checks recorded for the PR's head commit
(`POST /api/v1/repos/{repo}/checks/{sha}` or the `anvil_check_set` MCP tool); nothing is re-run.

## Mirrors

```sh
anvil mirror <repo> <remote-url> [--branch main] [--no-leak-check]
```

Pushes `refs/heads/<branch>` to the remote: an `https`, `http`, `ssh` or `file` URL, `[user@]host:path` or a local
path. Anything else, such as an option, `ext::<command>` or a value with whitespace, is refused; write a space in a
local path as `%20` in a `file://` URL. First it scans the branch for strings that look like GitHub, OpenAI,
Anthropic, Slack or AWS access keys and PEM private keys, and refuses to push when any match. `--no-leak-check` skips
the scan; use it only when you know why it matched.

## Webhooks and agent keys

```sh
anvil webhook ls
anvil webhook add <url> [--repo R] [--event E]... [--secret S]
anvil webhook rm <id>

anvil key create <name>       # prints a Bearer key once; only its hash is stored
anvil key ls
anvil key revoke <name>
```

A webhook with no `--event` (or with `*`) gets every event; with no `--repo`, every repo. See
[Webhooks](api.md#webhooks) for the payload and signature.

## Serving

```sh
anvil serve [--bind 127.0.0.1:7781] [--allowed-host HOST[:PORT]]... [--import-limit-mb MIB] [--ui-dir DIR]
anvil mcp                     # MCP over stdio
```

`serve` runs the REST API, the event stream, Git Smart HTTP and MCP over HTTP on one port. With `--ui-dir` (or
`ANVIL_UI_DIR`) it also serves a single-page app from that directory, falling back to its `index.html`; API, git
and MCP routes win.

Browsers get the UI's files and large JSON answers [gzipped](api.md#http-api). `serve` runs the system's `gzip` once for each
content and keeps the result in memory (up to 32 MiB each for files and JSON), so replacing a UI file needs no restart.
Without a `gzip` on the `PATH`, everything is sent uncompressed.

`serve` answers only to its bound address and to `127.0.0.1`, `localhost` and `[::1]` with the bound port
([why](../SECURITY.md#network-localhost-or-a-private-network-only)). To open it under another name or IP, such as a
tailnet name, a `tailscale serve` proxy or a UI dev server, pass `--allowed-host` once for each. `HOST:PORT` allows that
port only; `HOST` allows the bound port, 80 and 443:

```sh
anvil serve --allowed-host forge.example.ts.net:3443 --allowed-host localhost:5173
```

`--import-limit-mb` sets the largest [history import](api.md#history-import) body in MiB (default 128). Imports are held
in memory, so raise it only for as long as you need it.

An import is one write transaction, so nothing else can write until it is done. Meanwhile requests to the server wait, and
a separate `anvil` process fails with `database is locked` after 5 seconds. An import of 20 MB took about 1 second and one
of 100 MB about 10 seconds on a Mac mini. Run a large import when nobody else uses the forge, or split it into several
smaller ones.

## The background service

```sh
anvil timer install [--bind 127.0.0.1:7781] [--allowed-host HOST[:PORT]]... [--import-limit-mb MIB] [--force]
anvil timer status [--bind 127.0.0.1:7781] [--allowed-host HOST[:PORT]]... [--import-limit-mb MIB] [--json]
```

`install` writes and loads the user job `dev.anvil.serve` (launchd on macOS, systemd on Linux) running this
binary's `serve`, with the global `--forge-dir` and `--db` made absolute. It is idempotent; `--force` replaces a
job file that has other contents. `status` says whether the job is written, current and loaded, and how to fix it.

## Self-update

```sh
anvil self-update [--channel main|staging] [--tag TAG] [--dry-run] [--force] [--no-restart]
                  [--bin PATH] [--ui-dir DIR] [--repo OWNER/NAME] [--ui-repo OWNER/NAME]
```

- Finds the channel's newest published release (`build-<sha7>` for `main`, the `build-staging-<sha7>` prerelease
  for `staging`; drafts and `v0.x.y` milestones are skipped) on `jirathip-dev/anvil`, or the release `--tag` names. It uses the `gh` CLI.
- Downloads `anvil-<target>` beside the binary as `anvil.new`, checks it against the release's `SHA256SUMS` and
  against its own `--version`, keeps the old one as `anvil.old` and renames the new one into place.
- Restarts `dev.anvil.serve` if it is loaded, unless `--no-restart`. Does nothing when the running build already
  is the release's, unless `--force`.
- `--ui-dir` also installs the newest `anvil-ui-dist.tar.gz` from `jirathip-dev/anvil-ui` into that directory
  (`index.html` at the tarball's root or under one leading `dist/`).

### macOS signature

The `anvil-aarch64-apple-darwin` of each `build-<sha7>` and `v0.x.y` release is signed with a Developer ID Application
certificate (hardened runtime, identifier `anvil`) and notarized by Apple. The identity stays the same from build to
build. Releases made before signing was added and `build-staging-<sha7>` prereleases have only an ad-hoc signature,
which is tied to one build, so macOS may ask for a privacy permission again after an update to one of them. To check:

```sh
codesign -dvv ~/.local/bin/anvil                                   # Identifier=anvil, Authority=Developer ID Application
codesign -v -R=notarized --check-notarization ~/.local/bin/anvil   # silent when notarized
```
