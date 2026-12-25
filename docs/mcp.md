# MCP server

anvil speaks the [Model Context Protocol](https://modelcontextprotocol.io) (JSON-RPC 2.0, protocol version
`2025-03-26`) so an agent can work the forge directly: file and update issues, open and merge pull requests,
record checks and mirror branches. Each call goes through the same core as the CLI and the API, and is logged on
the event log under the caller's name.

## Two transports

**stdio**, for an agent on the same machine. The actor is `mcp:stdio`.

```json
{
  "mcpServers": {
    "anvil": { "command": "anvil", "args": ["mcp"] }
  }
}
```

Pass `--forge-dir` and `--db` before `mcp` if they are not the defaults.

**Streamable HTTP**, for an agent anywhere `anvil serve` is reachable. Every request needs a Bearer agent key; the
actor is `mcp:<key name>`.

```sh
anvil key create my-agent        # prints the key once; only its sha256 is stored
anvil key revoke my-agent        # the key stops working at once
```

```json
{
  "mcpServers": {
    "anvil": {
      "type": "http",
      "url": "http://127.0.0.1:7781/mcp",
      "headers": { "Authorization": "Bearer <key>" }
    }
  }
}
```

A missing, unknown or revoked key gets `401`. A `tools/call` over HTTP that writes and succeeds also ticks the
[event stream](api.md#events-and-the-stream); a read or a refused call does not.

## Methods

`initialize`, `ping`, `tools/list` and `tools/call`. Notifications get no reply (`202` over HTTP).

## The 15 tools

| Tool | Arguments (required in **bold**) | Does |
| --- | --- | --- |
| `anvil_repos_list` | | List repos with open issue and PR counts |
| `anvil_repo_create` | **`name`**, `default_branch` | Create a bare repo (with the protection hook) |
| `anvil_issues_list` | **`repo`**, `open` | List issues; `open` defaults to `true` |
| `anvil_issue_get` | **`repo`**, **`number`** | An issue and all its comments |
| `anvil_issue_create` | **`repo`**, **`title`**, `body`, `labels` | File an issue |
| `anvil_issue_update` | **`repo`**, **`number`**, `title`, `body`, `state`, `labels` | Edit an issue; `state` is `open` or `closed` (any case) |
| `anvil_issue_comment` | **`repo`**, **`number`**, **`body`** | Comment on an issue or a PR |
| `anvil_prs_list` | **`repo`**, `open` | List pull requests |
| `anvil_pr_create` | **`repo`**, **`head_branch`**, **`title`**, `base_branch`, `issue`, `body`, `draft` | Open a PR from a pushed branch; `base_branch` defaults to `staging`, `draft` to `false`; refused while a PR with the same head and base is open |
| `anvil_pr_update` | **`repo`**, **`number`**, `title`, `body`, `draft`, `state` | Edit an open PR's title, body, and/or draft status, or close or reopen it with `state` (`open` or `closed`); give at least one. A merged PR cannot be changed |
| `anvil_pr_diff` | **`repo`**, **`number`** | The PR's unified diff |
| `anvil_pr_merge` | **`repo`**, **`number`**, `allow_main` | Merge into the base; same rules as `anvil pr merge`. Closes other open PRs with the same head and base |
| `anvil_checks_list` | **`repo`**, **`sha`** | Check runs recorded for a commit; `sha` may be abbreviated |
| `anvil_check_set` | **`repo`**, **`sha`**, **`name`**, **`state`**, `summary` | Record a check on an existing commit. `sha` may be abbreviated and is resolved to the full commit; `state` must be `pending`, `pass` or `fail` (any case) |
| `anvil_mirror_push` | **`repo`**, **`remote_url`**, `branch`, `leak_check` | Leak-scanned push of a branch to a remote |

A tool's result is the JSON of the record it read or wrote, as text content. A refused call (an unknown repo, an
unknown issue or check state, a check on an unknown commit, a blank issue title, a merge into `main` without `allow_main`, a required check that has not
passed, a leak hit) comes back as a tool error with the reason, so the agent can read it and act.

## Try it

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"anvil_repos_list","arguments":{}}}' \
  | anvil mcp
```
