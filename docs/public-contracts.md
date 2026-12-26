# Public API contracts

## Branch protection and Git reads

- Git runs the protection hook for both filesystem and HTTP pushes. Preserve
  the existing chained hook so installing protection cannot silently drop a
  repository's earlier checks.
- Start git only through `git_command`. It sets `GIT_NO_REPLACE_OBJECTS=1`, so
  a stored `refs/replace/*` cannot make a review or leak scan read other
  objects than a merge or mirror push sends.
- A branch or tag can contain slashes. Resolve the full reference first, then
  try the longest matching branch or tag before treating the first segment as
  a commit. A directory can have the same name as part of a ref.
- Browse and search read stdout while a separate reader drains bounded
  stderr. Waiting on one pipe before reading the other can stall a Git child.
  Both consumers must reap the child when they stop reading early.

## [`crates/core/src/browse.rs`](../crates/core/src/browse.rs)

- `BrowseError::Invalid` — The request itself is malformed (bad repo name, ref, path or compare spec).

- `BrowseError::NotFound` — The repo, ref, path or commit does not exist.

- `BrowseError::TooLarge` — The file is over `MAX_RAW_BYTES`. `raw` checks the size before it reads the object. The HTTP
  API returns it as `413`.

- `BrowseError::Git` — git failed for another reason.

## [`crates/core/src/git.rs`](../crates/core/src/git.rs)

**`bare_path`**

The only way from a repo name to its directory. It lists the forge dir and needs an entry that equals `{repo}.git` byte
for byte, because a case-insensitive filesystem opens `demo.git` for `DEMO` while the database keeps the two names
apart, so `DEMO` would act on `demo` with default protection. Do not replace the listing with an existence check.

- `RepoNotFound` — No repo has exactly this name. The HTTP API returns it as `404`.

`init_bare_repo` returns an existing repo of the same spelling unchanged and refuses a name that matches another entry
when case is ignored, on every platform.

**Branch names and mirror remotes**

Every function here that puts a branch name in a git command calls `validate_branch_name` first. It accepts what git
stores under `refs/heads/`, except a leading `-`, which git allows in a pushed branch but reads as an option elsewhere.
`mirror_push` accepts only the remotes `validate_remote_url` lists, and also sets `GIT_ALLOW_PROTOCOL`, because a named
remote or `url.<base>.insteadOf` in the git config can still turn an accepted value into an `ext::` command.

**`merge_branch`**

Merge `head_branch` into `base_branch` inside the bare repo, without a clone or a worktree.

The tree comes from `git merge-tree --write-tree` and the commit from `git commit-tree`, so the cost does not grow with
the number of files in the repo. `.gitattributes` is read from the base commit (`--attr-source`), so rules such as
`merge=union` apply as they do in a checkout. This needs Git 2.41 or newer. Host settings that tune `git merge`
(`merge.*`, `diff.*`) are not used, and neither are `refs/replace/*` refs in the bare repo (`GIT_NO_REPLACE_OBJECTS=1`),
so what lands is the content of the checked SHA. `commit.gpgSign` still signs the merge. A refused merge can leave
unreferenced objects in the bare repo, which Git's normal garbage collection removes.

Feature heads are squashed into one commit titled `message` (see `MergeStrategy::for_head`). `staging`/`main`/
`master` heads get a `--no-ff` merge commit so the base keeps the head's full ancestry. Commits are written as
`identity`, and AI `Co-Authored-By:` trailers are stripped from the squash message.

Refuses when `head_branch` no longer points at `expected_head` (the SHA whose checks were verified). The push
carries `ANVIL_INTERNAL_MERGE=1` so the protection hook accepts it on a protected base branch.

Two exceptions apply to guarded production branches and approved snapshots:

- A guarded production branch (`main` or `master` with a `promotion.json` policy, including a symlink) also needs
  `ANVIL_PROMOTION_BASE` equal to the branch's current SHA. `ANVIL_INTERNAL_MERGE=1` alone is rejected with
  `guarded promotion requires approved base`.
- When the push environment carries `ANVIL_PROMOTION_BASE`, the merge is an approved snapshot: the snapshot is
  verified against that base and always lands as a merge commit with both parents and the snapshot's exact tree,
  whatever the head branch is called. A normal merge is computed first. If it fails or gives another tree, the
  snapshot's tree still lands, but only when the base is proven to hold nothing of its own (see
  `ensure_base_contained`).

The head is read as `refs/heads/<head_branch>` and must exist at `expected_head`, otherwise `HeadChanged`; a
same-named tag never stands in for a deleted branch. The base must be a plain
(non-symbolic) `refs/heads/<base_branch>`, so a symbolic `staging` -> `main` cannot advance production. The bare repo
then pushes the exact merge SHA to itself as `<sha>^{commit}`, so the receive hooks run as for any push, with a lease
on the base SHA the merge was computed from: a stale lease or a base that moved during receive-pack is `BaseMoved`
(retryable); other push failures such as hook rejections keep Git's message. A client-side `pre-push` hook in the bare
repo does not run.

- `HeadChanged` — The live or fetched head differs from the commit approved for this merge.

- `BaseMoved` — The base branch moved or was deleted while the merge was computed (the push lease failed).

- `MergeConflict` — Git could not merge the contents cleanly; the message names the conflicting files. Only this failure
  warrants a rebase.

The protection hook rejects every push to a symbolic branch ref, protected or not.

## [`crates/core/src/promotion.rs`](../crates/core/src/promotion.rs)

Only the forge host writes the promotion receipts (`promotion.json` and `promotion-ready.json` in the bare repo).
This is a trust boundary: neither PR content (branches, commits, titles or bodies) nor a check API call can grant
promotion approval. A guarded target accepts only a local snapshot approval that matches the receipt's repo, head,
base and policy.

**`ensure_base_contained`**

Prove that a production base holds no work of its own before a snapshot's tree replaces it. The base's first-parent
commits missing from the snapshot are matched by tree, oldest first, against the snapshot's first-parent staging
commits. Two limits set where those staging commits start, and the later one applies: the newest one the base already
contains, and the oldest one that contains the fork point, which is the first parent of the oldest missing base commit.
So once the base is merged into staging, only that merge and later staging commits can match, and a rollback or a
reverted hotfix on the base cannot match a staging tree from before the merge. The oldest of those staging commits is
the starting point, not something the base can match later, and matches may only move forward, so a rollback on the
base to an older staging tree does not count. Returning to the starting point or the last matched tree after unmatched
commits does not count either: a change picked onto the base and then reverted there, or a hotfix merged into both
branches and then reverted on the base, is refused, naming both commits.

A match alone does not prove that nothing was undone: staging can repeat an earlier tree, and a release can land on the
base after a revert. So every path the snapshot changes is also checked against each missing base commit that changed
it. The proof fails when the base holds the content from before that commit again. It also fails when the commit's own
version of the file is gone and the commit is not known to staging, meaning its tree is on no first-parent staging
commit and it does not merge one. The refusal names the last base commit to touch the path, and the unknown commit too.
If the last commit to touch the path is a snapshot merge, meaning its second parent is on the snapshot's first-parent
chain and has the same tree, the path came from staging and does not count as undone.

The base passes when its tip matches and nothing was undone. Otherwise the refusal lists the commits found by the path
check and every commit after the last match. If commits follow the newest snapshot merge, only the unmatched ones
after it are listed, because earlier promotions are not missing work. This shortens the list but never turns a refusal
into a pass. The proof is conservative: a hotfix also cherry-picked to staging, or added and reverted on the base, is
refused until the base is merged into staging. So is a squashed release that put a file back or replaced a hotfix's
version of it, if the snapshot changes that file again.

The proof only runs when a normal merge conflicts or does not give the tested tree. Any rollback on the base, full or
partial, can therefore be undone without a warning when the normal merge is clean and gives the tested tree. Examples
are rolling back the only squashed release, or only the last of several squashed releases that touched different files.
Merging the base into staging may not remove the undone work either, so an undo that must last has to be made on
staging too.

## [`crates/core/src/search.rs`](../crates/core/src/search.rs)

**`search_all`**

Search every hosted bare repo at its default branch, in repo-name order, until both lists hold `limit` rows.

Once a list is full, later repos are still probed for one more hit of that kind so `truncated` is only set when
more results really exist. A repo that fails is recorded in `repos_failed` and skipped, never failing the search.

## [`crates/core/src/service.rs`](../crates/core/src/service.rs)

**`import_history`**

The whole request is checked before the write transaction starts, and what depends on stored rows is checked inside it, so a
refused import leaves no row and emits no event. Issues and PRs share one number sequence and comments are stored by number
alone, so a number held by the other kind is refused even with `skip_existing`; skipping it would mix two threads. An open
PR for a head and base branch that already have one is refused with `DuplicatePrError`, like `create_pr`. Imported numbers
are capped at 2147483647 so that numbering can always continue. An open PR takes `head_sha` from its live branch when that
branch exists, because a stored head that differs would count as a move on the next read and change `updated_at`. The HTTP
contract is in [api.md](api.md#history-import).

**`create_pr`**

Refuses with `DuplicatePrError` when an open PR already has the same head and base branch. The check and the insert are
one SQL statement, so two processes cannot both create one.

**`update_pr`**

`state` moves a PR between `open` and `closed`. The current state is read again under the PR lock, so a close that waited
for a running merge finds the PR merged and is refused. Reopening refuses with `DuplicatePrError`, like `create_pr`.

**`failing_prs`**

An empty answer means that nothing failed, so a repo that cannot be read fails the whole call with an error that names it.
`list_prs` keeps the stored head when a branch cannot be read, but here a stale head would hide or invent a failure.
A missing repo, an unreadable config or `packed-refs`, and a broken branch ref are errors. A deleted branch is not: its PR
keeps the stored head. The failed states are `FAILED_CHECK_STATES` in `stats.rs`, which `ChecksSummary` counts too.

**`merge_pr`**

After the merge is recorded and its PR lock is released, every other open PR with the same head and base branch is closed
under its own lock. Holding both locks at once could deadlock two merges of the same pair. The merge has already landed at
that point, so a duplicate that cannot be closed (its lock stays busy) is reported as a `pr.close_failed` event and does
not fail the merge.

**`merge_reviewed`**

Land only the checked, reviewed head; never authorizes a production promotion. Refuses with `HeadChanged` when the
head branch is gone or no longer points at the PR's `head_sha`. The PR is recorded as merged with the head actually
fetched and merged, even if a concurrent read refreshed the branch tip.

**`set_protection` and `set_protection_with_token`**

`set_protection` is for trusted callers: the CLI, run as the forge's user. Anything that takes requests from the network
must call `set_protection_with_token`. It returns `WeakeningRefused` (HTTP `403`) and changes nothing when the change
drops a branch pattern or required check, or turns `reject_co_authored_by` off, without the repo's owner token. Settings
are read, compared and written in one write transaction, so two processes cannot undo each other's change.

**`set_check` and `list_checks`**

`verify_required_checks` compares the stored SHA with the PR's full head, so both functions first resolve `sha` with
`resolve_commit_id`. Git prefers a branch or tag named like a short SHA over the commit itself, so an id that resolves to
a commit not starting with it is refused. `set_check` fails before it writes: `BrowseError::NotFound` (HTTP `404`) for an
unknown repo or commit, any other error (HTTP `400`) for a malformed SHA or `state`. `list_checks` falls back to the
stored rows for a full SHA git no longer has, because the head of a merged and deleted branch can be pruned.

**`rotate_owner_token`**

Mint a new owner promotion/hotfix token for `repo` (replacing any previous one) and return it. Only its
sha256 is stored. Pass the token as `ANVIL_OWNER_TOKEN` or `git push -o anvil-owner-token=...`. On failure the
previous token stays valid in both the DB and the hook.

## [`crates/core/src/webhook.rs`](../crates/core/src/webhook.rs)

A webhook URL is an argument to `curl`, which supports many protocols and reads a leading `-` as an option.
`validate_webhook_url` accepts only `http` and `https` URLs with a host. `add_webhook` calls it before storing, and
`curl_command` calls it again because the database can hold URLs stored before the check existed. Such a subscription is
skipped without an error. Validation errors do not repeat the URL, which can contain credentials.
