# Security

Please report a vulnerability privately through
[GitHub's private vulnerability reporting](https://github.com/jirathip-dev/anvil/security/advisories/new), not in
a public issue. Include what you found, how to reproduce it and the version (`anvil --version`).

You get an answer within a week. Only the latest release gets fixes.

## The security model

anvil is a forge for one owner and their agents on machines they control. Know what it does and does not guard.

### Network: localhost or a private network only

- `anvil serve` binds `127.0.0.1:7781` by default. The REST API (`/api/v1`) and Git Smart HTTP (`/git/...`) have
  **no authentication**: anyone who can reach the port can read every repo, push feature branches, file issues,
  record checks and merge pull requests. The one exception is [weakening branch protection](#branch-protection).
- Expose it only on loopback or on a private network you trust, such as a tailnet or a VPN, restricted to your own
  devices. Never bind it to a public interface or put it behind a public reverse proxy.
- A web page open in the owner's browser can reach loopback too, so every route except `/mcp` checks who is asking and
  answers `403` otherwise:
  - `Host` must be the bound address, `127.0.0.1`, `localhost` or `[::1]` with the bound port, or a host given with
    `anvil serve --allowed-host`. This stops DNS rebinding, where a foreign name is pointed at `127.0.0.1`.
  - A write (any method but `GET`, `HEAD`, `OPTIONS` and `TRACE`) with an `Origin` must come from one of those same hosts.
    Without an `Origin`, a `Sec-Fetch-Site` other than `same-origin` or `none` is refused. The CLI, `curl` and `git` send
    neither header, so they keep working.
  - Every `POST` under `/api/v1` needs `Content-Type: application/json`, which a browser does not send to another site
    without asking first.
- `--allowed-host` trusts every page served from that host and port. Name only hosts you control. These checks are not
  authentication: any program that can reach the port can send the headers it likes.
- MCP over HTTP (`/mcp`) needs a Bearer agent key (`anvil key create`). Only the key's sha256 is stored, a key is
  shown once, and `anvil key revoke` ends it at once. Every MCP call is logged under the key's name.

### Branch protection

- Each repo's `pre-receive` hook runs inside `git receive-pack`, so it holds for Smart HTTP and for local pushes
  alike. On a protected branch (by default `main`, `master` and `staging`) it refuses deletion, force-pushes and
  direct pushes. Names match in any letter case, and a branch that differs only by case from an existing one is refused.
- The hook refuses creating or updating any ref outside `refs/heads/` and `refs/tags/`, and every git process anvil
  starts ignores `refs/replace/*`. So a diff, a file view and the mirror's leak scan read the same objects that a merge
  or a mirror push sends.
- The only ways past branch protection are anvil's own merge, which sets `ANVIL_INTERNAL_MERGE=1` on its push, and the
  repo's owner token. The daemon strips both variables before it runs git for a client, so over HTTP the token must be
  sent as `git push -o anvil-owner-token=<token>`. The token is random, shown once, and stored only as its sha256.
- Who may change the protection settings:
  - `anvil repos protect`, run on the forge host as the forge's user, may change anything. Only it can create or rotate
    the owner token.
  - `PATCH /api/v1/repos/{repo}/protection` lets anyone who can reach the port add protection: more branches, more
    required checks, or turning on `reject_co_authored_by`.
  - A `PATCH` that weakens protection (drops a branch pattern or a required check, or turns `reject_co_authored_by` off)
    must carry the repo's owner token in an `X-Anvil-Owner-Token` header, or it gets `403` and changes nothing. On a
    repo without an owner token it is always refused.
  - MCP has no tool that changes protection.
- A merge also needs every required check (`anvil repos protect --require-check`) to be `pass` on the pull
  request's live head commit, and refuses a `main` or `master` base (in any letter case) unless `allow_main` is given.
- Protection guards against mistakes and misbehaving agents on the network path. It does not guard against someone
  with a shell as the forge's user: they can edit the hooks or the database directly.

### Mirrors and webhooks

- `anvil mirror` scans the branch for strings that look like access tokens and private keys before it pushes to a
  remote, and refuses on a hit. It pushes only over `https`, `http`, `ssh` and local paths, so a remote cannot name a
  command to run (`--receive-pack=`, `ext::`). The scan is a safety net, not a secret scanner: keep secrets out of the repo.
- Webhooks are delivered only to `http` and `https` URLs. Other schemes and values that `curl` would read as an option are
  refused when the webhook is added and again before each delivery.
- Webhooks are signed with HMAC-SHA256 over the raw body (`X-Anvil-Signature-256`) when given a secret; verify the
  signature before acting on a payload.
