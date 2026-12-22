# Public API contracts

## Branch protection and Git reads

- Git runs the protection hook for both filesystem and HTTP pushes. Preserve
  the existing chained hook so installing protection cannot silently drop a
  repository's earlier checks.
- A branch or tag can contain slashes. Resolve the full reference first, then
  try the longest matching branch or tag before treating the first segment as
  a commit. A directory can have the same name as part of a ref.
- Browse and search read stdout while a separate reader drains bounded
  stderr. Waiting on one pipe before reading the other can stall a Git child.
  Both consumers must reap the child when they stop reading early.

## [`crates/core/src/browse.rs`](../crates/core/src/browse.rs)

- `BrowseError::Invalid` — The request itself is malformed (bad repo name, ref, path or compare spec).

- `BrowseError::NotFound` — The repo, ref, path or commit does not exist.

- `BrowseError::Git` — git failed for another reason.

## [`crates/core/src/git.rs`](../crates/core/src/git.rs)

**`merge_branch`**

Merge `head_branch` into `base_branch` in an isolated temporary clone and push back to bare repo.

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
  verified against that base and always lands as a `--no-ff` merge, whatever the head branch is called.

The head is fetched as `refs/heads/<head_branch>` and must exist at `expected_head`, otherwise `HeadChanged`; a
same-named tag never stands in for a deleted branch. The clone must be on `refs/heads/<base_branch>` and the base must
be a plain (non-symbolic) branch, so a symbolic `staging` -> `main` cannot advance production. The exact merge SHA is
pushed as `<sha>^{commit}` with a lease on the cloned base SHA: a stale lease or a base that moved during receive-pack
is `BaseMoved` (retryable); other push failures such as hook rejections keep Git's message.

- `HeadChanged` — The live or fetched head differs from the commit approved for this merge.

- `BaseMoved` — The base branch moved or was deleted between the merge clone and the push.

- `MergeConflict` — Git left unresolved index entries. Only this failure warrants a rebase.

The protection hook rejects every push to a symbolic branch ref, protected or not.

## [`crates/core/src/promotion.rs`](../crates/core/src/promotion.rs)

Only the forge host writes the promotion receipts (`promotion.json` and `promotion-ready.json` in the bare repo).
This is a trust boundary: neither PR content (branches, commits, titles or bodies) nor a check API call can grant
promotion approval. A guarded target accepts only a local snapshot approval that matches the receipt's repo, head,
base and policy.

## [`crates/core/src/search.rs`](../crates/core/src/search.rs)

**`search_all`**

Search every hosted bare repo at its default branch, in repo-name order, until both lists hold `limit` rows.

Once a list is full, later repos are still probed for one more hit of that kind so `truncated` is only set when
more results really exist. A repo that fails is recorded in `repos_failed` and skipped, never failing the search.

## [`crates/core/src/service.rs`](../crates/core/src/service.rs)

**`merge_reviewed`**

Land only the checked, reviewed head; never authorizes a production promotion. Refuses with `HeadChanged` when the
head branch is gone or no longer points at the PR's `head_sha`. The PR is recorded as merged with the head actually
fetched and merged, even if a concurrent read refreshed the branch tip.

**`rotate_owner_token`**

Mint a new owner promotion/hotfix token for `repo` (replacing any previous one) and return it. Only its
sha256 is stored. Pass the token as `ANVIL_OWNER_TOKEN` or `git push -o anvil-owner-token=...`. On failure the
previous token stays valid in both the DB and the hook.
