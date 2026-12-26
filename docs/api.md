# HTTP API

`anvil serve` (default `127.0.0.1:7781`) serves four things on one port:

| Path | What |
| --- | --- |
| `/api/v1/...` | The REST API below: JSON in, JSON out |
| `/api/v1/stream` | Server-sent events: a tick whenever state changes |
| `/git/<repo>.git/...` | Git Smart HTTP (clone, fetch, push) |
| `/mcp` | MCP over Streamable HTTP, with a Bearer agent key ([mcp.md](mcp.md)) |

With `--ui-dir`, any other path serves the web UI.

A request with `Accept-Encoding: gzip` gets text, script, WebAssembly, SVG and font files of the web UI from 1 KiB, and
JSON answers to a `GET` under `/api/v1` from 32 KiB, with `Content-Encoding: gzip`. Each UI file has a separate `ETag` for
its plain and its gzipped form. `/git/` and `/mcp` answers are never compressed by anvil.

The REST API and git routes have **no authentication**: bind anvil to `127.0.0.1` or a private network you
trust, never to a public interface ([SECURITY.md](../SECURITY.md)). Writes accept an optional `"actor"` field that
is recorded on the event log (default `http`). Errors come back as `{"error": "..."}` with a 4xx or 5xx status.

Every route except `/mcp` answers `403` to a `Host` that is not the bound address, a loopback name with the bound port or
an [`--allowed-host`](commands.md#serving), and to a write whose `Origin` is not one of those. Every `POST` under `/api/v1`
needs `Content-Type: application/json` (`415` otherwise), including `/merge`, where `{}` is enough.

`{repo}` must be the repo's exact name: another spelling (`DEMO` for `demo`) is `404 Not Found` on every route, git
included, even on a case-insensitive filesystem.

## Git Smart HTTP

```sh
git clone http://127.0.0.1:7781/git/<repo>.git
git push http://127.0.0.1:7781/git/<repo>.git <branch>
```

Requests go to `git http-backend` with the forge dir as its root, so every repo under it is served by its exact name,
and pushes run the repo's hooks, including [branch protection](commands.md#branch-protection). The daemon strips
`ANVIL_INTERNAL_MERGE` and `ANVIL_OWNER_TOKEN` from its own environment before running git, so the only way to
give the owner token on a push over HTTP is `git push -o anvil-owner-token=<token>`. Request bodies are capped at 128 MiB.
Gzipped request bodies (`Content-Encoding: gzip`) and Git protocol v2 (`Git-Protocol: version=2`) are supported.

## Repositories and protection

| Method | Path | Body / query | Returns |
| --- | --- | --- | --- |
| `GET` | `/api/v1/health` | | `{"ok": true, "service": "anvil", "features": ["repos", ...]}` |
| `GET` | `/api/v1/repos` | | repos with default branch and open issue/PR counts |
| `POST` | `/api/v1/repos` | `{"name", "default_branch"?}` | the new repo |
| `GET` | `/api/v1/repos/{repo}/protection` | | protection settings |
| `PATCH` | `/api/v1/repos/{repo}/protection` | `{"protected_branches"?, "require_checks"?, "reject_co_authored_by"?}` | protection settings |

Protection settings look like this; `PATCH` replaces each field it is given and leaves the others alone:

```json
{
  "repo": "demo",
  "protected_branches": ["main", "master", "staging"],
  "require_checks": ["gatekeeper"],
  "owner_token_set": false,
  "reject_co_authored_by": false,
  "updated_at": 1766102400
}
```

A `PATCH` that only adds protection needs no credential. One that weakens it must send the repo's owner token in an
`X-Anvil-Owner-Token` header. Weakening means leaving out a stored branch pattern or required check, or turning
`reject_co_authored_by` off. Patterns are compared as text in any letter case, so replacing `main` with `*` counts as
weakening too. Without the right token the answer is `403` and nothing changes. A repo without an owner token refuses
every weakening `PATCH`; use `anvil repos protect` on the forge host, which needs no token.

```sh
curl -X PATCH -H 'Content-Type: application/json' -H "X-Anvil-Owner-Token: $TOKEN" \
  -d '{"require_checks": []}' http://127.0.0.1:7781/api/v1/repos/demo/protection
```

Creating a repo that already exists keeps its settings. A name that differs from an existing repo only by case is
refused with `400 Bad Request` on every platform.

The owner token is set only from the CLI (`anvil repos protect <repo> --rotate-owner-token`).

## Issues and comments

| Method | Path | Body / query | Returns |
| --- | --- | --- | --- |
| `GET` | `/api/v1/repos/{repo}/issues` | `?open=true\|false` | issues |
| `POST` | `/api/v1/repos/{repo}/issues` | `{"title", "body"?, "labels"?}` | the new issue |
| `GET` | `/api/v1/repos/{repo}/issues/{n}` | | the issue |
| `PATCH` | `/api/v1/repos/{repo}/issues/{n}` | `{"title"?, "body"?, "state"?, "labels"?}` | the issue |
| `GET` | `/api/v1/repos/{repo}/issues/{n}/comments` | | comments |
| `POST` | `/api/v1/repos/{repo}/issues/{n}/comments` | `{"body", "author"?}` | the new comment |

Issues and pull requests share one number sequence per repo, so comments on a PR use the same path.

`state` is `open` or `closed`, in any case and stored lowercase. Any other value, or a `title` that is empty or only
whitespace, gets a `400` and changes nothing. Filing an issue in a repo that does not exist gets a `404`.

## Pull requests and checks

| Method | Path | Body / query | Returns |
| --- | --- | --- | --- |
| `GET` | `/api/v1/repos/{repo}/prs` | `?open=true\|false` | pull requests |
| `POST` | `/api/v1/repos/{repo}/prs` | `{"head_branch", "base_branch", "title", "body"?, "issue"?, "draft"?}` | the new PR |
| `GET` | `/api/v1/repos/{repo}/prs/{n}` | | the PR |
| `PATCH` | `/api/v1/repos/{repo}/prs/{n}` | `{"title"?, "body"?, "draft"?, "state"?}` | the edited PR |
| `GET` | `/api/v1/repos/{repo}/prs/{n}/diff` | | the unified diff |
| `POST` | `/api/v1/repos/{repo}/prs/{n}/merge` | `{"allow_main"?}` | the merged PR |
| `POST` | `/api/v1/repos/{repo}/prs/{n}/merge-reviewed` | `{"expected_head", "actor"?}` | the merged PR at that head |
| `GET` | `/api/v1/prs/failing` | | open PRs with a failed check, in every repo |
| `GET` | `/api/v1/repos/{repo}/checks/{sha}` | | check runs for a commit |
| `POST` | `/api/v1/repos/{repo}/checks/{sha}` | `{"name", "state", "summary"?}` | the check run |

For automated landing, post the full hexadecimal commit ID to `merge-reviewed`. Anvil compares it with the live
head under the PR lock and verifies the branch again before merging. This route requires `drover/checks` plus
the repo's required checks at that same commit. It rejects drafts and never permits `main` or `master`.
Unknown fields (including `allow_main`) and missing IDs are rejected. A changed head, or a base branch that moved
or was deleted during the merge, returns `409 Conflict`; other push failures (e.g. a hook rejection) return
`400 Bad Request` with Git's own message. A symbolic base branch is refused.
Only a Git content conflict carries the additional field `"code": "merge_conflict"`. Refresh the PR and obtain
a fresh grant before retrying. Deploy the server first. A client must stop if this route is unavailable, because
older servers can silently ignore extra fields on `/merge`.

A check's `{sha}` is a commit in the repo, as a full or abbreviated hex id in any letter case. It is resolved to the
full commit, and the check is stored and returned under the full lowercase SHA; `GET` resolves it the same way. A value
that is not 4 to 64 hex digits gets a `400`. An unknown repo, or an id that is unknown, ambiguous or not a commit, gets a
`404`. Push the commit before posting its checks. `GET` still finds the checks of a commit git has pruned by its full SHA.

`state` is `pending`, `pass` or `fail`, in any case and stored lowercase. Any other value, such as GitHub's `success`,
gets a `400`. A refused check stores nothing. Only `pass` satisfies a required check. Posting the same `name` for the
same commit again replaces it.

`GET /api/v1/prs/failing` lists every open, non-draft PR in any repo that has at least one failed check on its newest
commit. The newest `updated_at` is first, there is no limit on rows, and the answer is `[]` when there are none:

```json
[
  {
    "repo": "demo",
    "number": 13,
    "title": "Parse dates in UTC",
    "head_branch": "feature/utc",
    "base_branch": "staging",
    "head_sha": "<full sha>",
    "updated_at": 1798209647,
    "failed_checks": 1
  }
]
```

A failed check is one that `checks.failed` in the repo's stats counts too. Heads are re-read from the branches first, so a
failure on an older commit does not count; a PR whose branch is deleted keeps its last known head. If the repo or branch of
an open, non-draft PR cannot be read, the whole request is a `500` with an error that names the repo.

A merge refuses a draft PR with
`409 Conflict` (`"cannot merge a draft pull request"`), refuses a `main` or `master` base without
`"allow_main": true`, and refuses while any required check is not `pass` on the PR's live head. A `PATCH` to a
PR needs at least one of `title`, `body`, `draft` or `state` (`400` otherwise; `404` for a missing PR). A PR's head
is re-read from the branch whenever it is listed or fetched; when it moved, a `pr.synchronize` event is logged.

A `PATCH` with `"state": "closed"` closes a PR without merging it, and `"state": "open"` reopens a closed one; any
other value is `400`. Asking for the state the PR already has changes nothing. A closed PR takes no other edit unless
the same request reopens it. A merged PR refuses every `PATCH` with `400`, so it can be neither closed nor reopened.

A repo holds one open PR per `head_branch` and `base_branch` pair. Creating a second one, or reopening a closed one
while another is open, is `409 Conflict` with an error that names the open PR. When a PR merges, any other open PR
with the same pair (left from an older version) is closed; its `pr.closed` event carries `"duplicate_of": <merged PR>`.

```sh
curl -s -X POST http://127.0.0.1:7781/api/v1/repos/demo/prs \
  -H 'Content-Type: application/json' \
  -d '{"head_branch":"feature/utc","base_branch":"staging","title":"Parse dates in UTC","body":"Fixes #1"}'
```

## History import

| Method | Path | Body | Returns |
| --- | --- | --- | --- |
| `POST` | `/api/v1/repos/{repo}/import` | `{"issues"?, "prs"?, "skip_existing"?, "actor"?}` | the counts below |

For a one-time move from another forge: it stores issues, pull requests and their comments with their original numbers,
states, labels and timestamps. The import is all or nothing: if one item is refused, nothing is stored. Create the repo
first, and push its branches before you import open PRs.

| Item | Required | Optional |
| --- | --- | --- |
| `issues[]` | `number`, `title`, `created_at`, `updated_at` | `body`, `state` (`open`), `labels`, `closed_at`, `comments` |
| `prs[]` | `number`, `title`, `head_branch`, `base_branch`, `created_at`, `updated_at` | `body`, `state` (`open`), `draft`, `labels`, `issue`, `head_sha`, `merge_sha`, `merged_at`, `comments` |
| `comments[]` | `author`, `body`, `created_at` | |

- Every timestamp is a whole number of **seconds** since the Unix epoch, not milliseconds.
- `number` and a PR's `issue` are from 1 to 2147483647. Issues and PRs share one number sequence, so a number can be used
  once in a payload, and an issue cannot take a PR's number or the reverse. New issues and PRs continue after the highest
  number. A PR's `issue` is stored as given, even if the repo has no such issue.
- `state` is `open` or `closed`, and for a PR also `merged`, in any case and stored lowercase. `closed_at` is only for a
  closed issue; `merged_at` and `merge_sha` are only for a merged PR. They may be left out there. GitHub also gives open
  PRs a `merge_commit_sha`: do not send it.
- An issue `title` must not be blank, and both branches must be valid branch names. The branches need not exist.
- For an open PR whose `head_branch` is in the repo, `head_sha` is read from that branch and the value you send is not
  used, so its timestamps stay as sent. For any other PR it is stored as sent, in lowercase. If you push the branch of an
  open PR only after the import, the PR can look moved: that sets `updated_at` and logs `pr.synchronize`.
- The comments of one item may be in any order; they are stored oldest `created_at` first.
- An open PR counts for the rule of one open PR per `head_branch` and `base_branch` pair.

By default a number that is already in the repo is refused. With `"skip_existing": true`, an issue whose number is already
an issue, or a PR whose number is already a PR, is left exactly as it is and counted as skipped, so a repeated import adds
nothing twice. **Changed fields and new comments of a skipped item are dropped.** The payload must still be valid.

```json
{ "issues_imported": 1, "issues_skipped": 0, "prs_imported": 1, "prs_skipped": 0, "comments_imported": 2 }
```

| Status | When |
| --- | --- |
| `400` | an invalid field, a number used twice, or a number already in the repo; also JSON that cannot be parsed |
| `404` | the repo does not exist |
| `409` | an open PR for the same head and base branch exists, in the repo or earlier in the payload |
| `413` | the body is over the size limit |
| `422` | a required field is missing or has the wrong type |

`413`, `422` and the `400` for JSON that cannot be parsed have a plain text body instead of `{"error"}`. The body may be up
to 128 MiB; [`--import-limit-mb`](commands.md#serving) changes that. Other `/api/v1` routes keep a 2 MB limit. A large
import [blocks other work](commands.md#serving) while it is stored.

A successful import logs one `history.imported` event whose data is the counts, also when everything was skipped. Its items
log no events of their own.

```sh
curl -s -X POST http://127.0.0.1:7781/api/v1/repos/demo/import -H 'Content-Type: application/json' -d '{
  "skip_existing": true,
  "issues": [{ "number": 42, "title": "Dates are off by one", "state": "closed", "labels": ["bug"],
    "created_at": 1700000100, "updated_at": 1700000300, "closed_at": 1700000300,
    "comments": [{ "author": "alice", "body": "Seen in UTC+7", "created_at": 1700000150 }] }],
  "prs": [{ "number": 43, "issue": 42, "title": "Parse dates in UTC", "state": "merged",
    "head_branch": "feature/utc", "base_branch": "main", "created_at": 1700000200, "updated_at": 1700000300,
    "merged_at": 1700000300 }]
}'
```

## Mirrors

| Method | Path | Body | Returns |
| --- | --- | --- | --- |
| `POST` | `/api/v1/repos/{repo}/mirror` | `{"remote_url", "branch"?, "leak_check"?}` | `{"sha"}` |

`branch` defaults to `main` and `leak_check` to `true`. A `remote_url` or `branch` that git could read as an option or a
command is refused with `400`; see [Mirrors](commands.md#mirrors).

## Browsing (read only)

| Method | Path | Query | Returns |
| --- | --- | --- | --- |
| `GET` | `/api/v1/repos/{repo}/branches` | | branches and tags |
| `GET` | `/api/v1/repos/{repo}/tree/{ref}[/{path}]` | | a directory listing |
| `GET` | `/api/v1/repos/{repo}/blob/{ref}/{path}` | | a file |
| `GET` | `/api/v1/repos/{repo}/raw/{ref}/{path}` | | the file's bytes, up to 16 MiB |
| `GET` | `/api/v1/repos/{repo}/commits/{ref}` | `?limit=&skip=` | the log from a ref |
| `GET` | `/api/v1/repos/{repo}/commit/{sha}` | | one commit with its diff |
| `GET` | `/api/v1/repos/{repo}/compare/{base}...{head}` | `?limit=` | commits and diff since the merge base |

A ref that contains `/` (`feature/utc`) is matched against the repo's branches and tags. `compare` also takes
`base..head` for a straight tree diff.

`raw` takes the same refs and paths as `blob`: a missing file is `404` and a directory is `400`. A file over 16 MiB is
`413`. `Content-Type` follows the file extension for PNG, JPEG, GIF, WebP, SVG, AVIF and ICO images; anything else is
`application/octet-stream`. Every `raw` response has `X-Content-Type-Options: nosniff` and
`Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox`, so an SVG opened directly cannot run
script on the forge's origin.

## Features

`features` in `/api/v1/health` lists what this server supports, so a client does not have to probe slow routes. The answer
is fixed for a build and reads neither git nor the database.

| Feature | Routes |
| --- | --- |
| `repos`, `issues`, `prs`, `checks` | the repository, issue, pull request and check routes above |
| `events`, `stream` | `/api/v1/events` and `/api/v1/stream` |
| `browse` | `branches`, `tree`, `blob`, `commits`, `commit`, `compare` and `search` |
| `protection` | `/api/v1/repos/{repo}/protection` |
| `stats` | `/api/v1/repos/{repo}/stats[/{ref}]` |
| `raw` | `/api/v1/repos/{repo}/raw/{ref}/{path}` |
| `failing_prs` | `/api/v1/prs/failing` |

A name that is missing means the server does not have those routes. A server without `features` is older than this list, so
probe it instead.

## Events and the stream

| Method | Path | Query | Returns |
| --- | --- | --- | --- |
| `GET` | `/api/v1/events` | `?repo=&limit=` | the newest events, newest first |
| `GET` | `/api/v1/stream` | | `text/event-stream` |

The stream sends an `update` event with data `init` on connect and `tick` after each change, plus a `ping`
keep-alive every 15 seconds. It carries no payload: on a tick, re-read what you show.

Event kinds: `repo.created`, `repo.protection`, `repo.owner_token_rotated`, `repo.mirrored`, `issue.opened`,
`issue.updated`, `issue.commented`, `pr.opened`, `pr.edited`, `pr.closed`, `pr.reopened`, `pr.close_failed`,
`pr.synchronize`, `pr.merged`, `pr.commented`, `check.updated`, `history.imported`.

## Webhooks

| Method | Path | Body | Returns |
| --- | --- | --- | --- |
| `GET` | `/api/v1/webhooks` | | subscriptions |
| `POST` | `/api/v1/webhooks` | `{"url", "repo"?, "events"?, "secret"?}` | the subscription |
| `DELETE` | `/api/v1/webhooks/{id}` | | `{"removed": true\|false}` |

`url` must start with `http://` or `https://`, name a host, and contain no whitespace or control characters; anything
else is `400`.

Each matching event is `POST`ed as JSON, fire and forget, with an 8 second timeout:

```json
{ "event": "pr.merged", "repo": "demo", "actor": "cli", "ts": 1766102400, "data": { "number": 2, "merge_sha": "…", "base": "staging" } }
```

Headers: `X-Anvil-Event: <kind>`, and when the subscription has a secret,
`X-Anvil-Signature-256: sha256=<hex HMAC-SHA256 of the raw body>`. Verify it with a constant-time compare.
