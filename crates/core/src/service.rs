use crate::browse::{BrowseError, BrowseResult};
use crate::db::AnvilStore;
use crate::git;
use crate::model::{
    AgentKeyInfo, BranchProtection, CheckRun, ForgeEvent, HookReport, ImportSummary, Issue, IssueComment, LineAnchor,
    PullRequest, RepoInfo, WebhookSub,
};
use crate::stats::{self, ChecksSummary, RepoStats, StatsReport, STATS_VERSION};
use crate::{browse, db, diff_lines, protect, webhook};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Closing keywords recognised in a PR body, matched case-insensitively (`Fixes #12`, `closes: #3`).
const CLOSING_KEYWORDS: &[&str] = &[
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

/// Returns every issue number in `body` named by a closing keyword (`Fixes #N`, `**Closes** #N`, `(resolves #N)`,
/// `repo#N`, `owner/repo#N`), in order. Markdown emphasis and surrounding punctuation are ignored. Blockquote lines
/// (`> ...`) are skipped as quoted text. References that name a different repo than `repo` are skipped.
#[must_use]
pub(crate) fn extract_issue_refs(body: &str, repo: &str) -> Vec<u64> {
    let words: Vec<&str> = body
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .flat_map(str::split_whitespace)
        .collect();
    words
        .iter()
        .zip(words.iter().skip(1))
        .filter_map(|(word, next)| {
            let keyword = word
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .to_ascii_lowercase();
            if !CLOSING_KEYWORDS.contains(&keyword.as_str()) {
                return None;
            }
            parse_issue_token(next, repo)
        })
        .collect()
}

/// Parses `#N`, `repo#N` or `owner/repo#N` (with surrounding markdown/punctuation) into `N` when it targets `repo`.
fn parse_issue_token(token: &str, repo: &str) -> Option<u64> {
    let token = token.trim_start_matches(['*', '_', '~', '`', '(', '[', '"', '\'']);
    let (target, rest) = token.split_once('#')?;
    let target_repo = target.rsplit('/').next().unwrap_or_default();
    if !target.is_empty() && target_repo != repo {
        return None;
    }
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u64>().ok().filter(|n| *n > 0)
}

/// Commit subject for merging `pr`: `<title> (#<issue or PR>)` for a squashed feature branch (left alone when the
/// title already ends in that reference), `Merge PR #N: <title>` for a `staging`/`main`/`master` promotion.
fn merge_message(pr: &PullRequest) -> String {
    match git::MergeStrategy::for_head(&pr.head_branch) {
        git::MergeStrategy::NoFf => format!("Merge PR #{}: {}", pr.number, pr.title),
        git::MergeStrategy::Squash => {
            let title = pr.title.trim();
            let reference = format!("(#{})", pr.issue.unwrap_or(pr.number));
            if title.ends_with(&reference) {
                title.to_string()
            } else {
                format!("{title} {reference}")
            }
        }
    }
}

/// Returned by [`AnvilService::merge_pr`] when attempting to merge a draft pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DraftMergeError;

impl std::fmt::Display for DraftMergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot merge a draft pull request")
    }
}

impl std::error::Error for DraftMergeError {}

/// Returned by [`AnvilService::update_pr`], [`AnvilService::merge_pr`], or
/// [`AnvilService::import_from_drover_v1`] when a PR's lock cannot be acquired within the
/// contention timeout or is already held by an enclosing merge hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrLockBusyError {
    target: Option<(String, u64)>,
    detail: String,
}

impl std::fmt::Display for PrLockBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.target {
            Some((repo, number)) => write!(f, "PR {repo} #{number} is busy: {}", self.detail),
            None => write!(f, "PR import lock is busy: {}", self.detail),
        }
    }
}

impl std::error::Error for PrLockBusyError {}

/// Default upper bound for waiting on a contended per-PR edit/merge lock.
const DEFAULT_PR_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Internal env var propagated to Git hooks during `merge_pr` carrying active PR lock file paths
/// so a synchronous hook attempting to mutate the same PR fails fast instead of waiting for timeout.
const ACTIVE_PR_LOCK_ENV: &str = "ANVIL_ACTIVE_PR_LOCK";

/// Gate lock file inside `<canonical_db>.pr-locks/` coordinating bulk imports with per-PR locks.
/// The leading `.` guarantees it never collides with a valid repository name.
const IMPORT_GATE_LOCK_FILE: &str = ".import.lock";

/// Initial and maximum polling backoff when waiting on a contended file lock.
const FILE_LOCK_INIT_BACKOFF: Duration = Duration::from_millis(2);
const FILE_LOCK_MAX_BACKOFF: Duration = Duration::from_millis(50);

/// Commits whose stats stay cached per repo; older rows are pruned on write.
const STATS_CACHE_PER_REPO: u32 = 32;

pub struct AnvilService {
    pub forge_dir: PathBuf,
    store: Mutex<AnvilStore>,
    pr_locks: PrLockBackend,
    pr_lock_timeout: Duration,
}

impl AnvilService {
    pub fn open(forge_dir: PathBuf, db_path: &Path) -> Result<Self> {
        let store = AnvilStore::open(db_path)?;
        let pr_locks = PrLockBackend::for_store(&store)?;
        Ok(Self {
            forge_dir,
            store: Mutex::new(store),
            pr_locks,
            pr_lock_timeout: DEFAULT_PR_LOCK_TIMEOUT,
        })
    }

    pub fn open_memory(forge_dir: PathBuf) -> Result<Self> {
        let store = AnvilStore::open_memory()?;
        Ok(Self {
            forge_dir,
            store: Mutex::new(store),
            pr_locks: PrLockBackend::Memory(MemoryPrLocks::default()),
            pr_lock_timeout: DEFAULT_PR_LOCK_TIMEOUT,
        })
    }

    /// Override the maximum time [`Self::update_pr`], [`Self::merge_pr`], and
    /// [`Self::import_from_drover_v1`] wait for a contended PR lock.
    #[must_use]
    pub fn with_pr_lock_timeout(mut self, timeout: Duration) -> Self {
        self.pr_lock_timeout = timeout;
        self
    }

    fn with_store<R>(&self, f: impl FnOnce(&mut AnvilStore) -> Result<R>) -> Result<R> {
        let mut guard = self.store.lock().map_err(|_| anyhow!("anvil store lock poisoned"))?;
        f(&mut guard)
    }

    fn emit(&self, repo: &str, kind: &str, actor: &str, data: &Value) {
        let subs = self
            .with_store(|s| {
                let _ = s.log_event(repo, kind, actor, data)?;
                s.matching_webhooks(repo, kind)
            })
            .unwrap_or_default();
        if subs.is_empty() {
            return;
        }
        let payload = json!({
            "event": kind,
            "repo": repo,
            "actor": actor,
            "ts": AnvilStore::now_ts(),
            "data": data,
        })
        .to_string();
        for (url, secret) in subs {
            webhook::deliver_async(url, &secret, kind.to_string(), payload.clone());
        }
    }

    pub fn list_repos(&self) -> Result<Vec<RepoInfo>> {
        let bare = git::list_bare_repos(&self.forge_dir)?;
        let counts = self.with_store(|s| s.all_repo_counts())?;
        Ok(bare
            .into_iter()
            .map(|b| {
                let (open_issues, open_prs) = counts.get(&b.name).copied().unwrap_or((0, 0));
                RepoInfo {
                    name: b.name,
                    path: b.path.display().to_string(),
                    default_branch: b.default_branch,
                    branches: b.branches,
                    open_issues,
                    open_prs,
                }
            })
            .collect())
    }

    pub fn create_repo(&self, name: &str, default_branch: &str, actor: &str) -> Result<RepoInfo> {
        let path = git::init_bare_repo(&self.forge_dir, name, default_branch)?;
        self.install_protection_hook(name)?;
        self.emit(
            name,
            "repo.created",
            actor,
            &json!({ "default_branch": default_branch }),
        );
        Ok(RepoInfo {
            name: name.to_string(),
            path: path.display().to_string(),
            default_branch: if default_branch.is_empty() {
                "main".into()
            } else {
                default_branch.into()
            },
            branches: Vec::new(),
            open_issues: 0,
            open_prs: 0,
        })
    }

    pub fn list_issues(&self, repo: &str, open_only: bool) -> Result<Vec<Issue>> {
        git::validate_repo_name(repo)?;
        self.with_store(|s| s.list_issues(repo, open_only))
    }

    pub fn get_issue(&self, repo: &str, number: u64) -> Result<Issue> {
        git::validate_repo_name(repo)?;
        self.with_store(|s| s.get_issue(repo, number))
    }

    pub fn create_issue(&self, repo: &str, title: &str, body: &str, labels: &[String], actor: &str) -> Result<Issue> {
        git::validate_repo_name(repo)?;
        let issue = self.with_store(|s| s.create_issue(repo, title, body, labels))?;
        self.emit(
            repo,
            "issue.opened",
            actor,
            &json!({ "number": issue.number, "title": issue.title }),
        );
        Ok(issue)
    }

    #[allow(clippy::too_many_arguments, reason = "service wrapper mirrors store columns cleanly")]
    pub fn update_issue(
        &self,
        repo: &str,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        state: Option<&str>,
        labels: Option<&[String]>,
        actor: &str,
    ) -> Result<Issue> {
        git::validate_repo_name(repo)?;
        let issue = self.with_store(|s| s.update_issue(repo, number, title, body, state, labels))?;
        self.emit(
            repo,
            "issue.updated",
            actor,
            &json!({ "number": issue.number, "state": issue.state }),
        );
        Ok(issue)
    }

    pub fn list_comments(&self, repo: &str, number: u64) -> Result<Vec<IssueComment>> {
        git::validate_repo_name(repo)?;
        self.with_store(|s| s.list_comments(repo, number))
    }

    pub fn add_comment(&self, repo: &str, number: u64, author: &str, body: &str) -> Result<IssueComment> {
        git::validate_repo_name(repo)?;
        let comment = self.with_store(|s| s.add_comment(repo, number, author, body, None))?;
        self.emit(
            repo,
            "issue.commented",
            author,
            &json!({ "number": number, "comment_id": comment.id }),
        );
        Ok(comment)
    }

    /// Build an inline-comment anchor from optional request fields. All absent → `None` (a general comment);
    /// otherwise `file_path` and `line` are required and `side` defaults to `"new"`.
    pub fn line_anchor(file_path: Option<&str>, line: Option<u64>, side: Option<&str>) -> Result<Option<LineAnchor>> {
        if file_path.is_none() && line.is_none() && side.is_none() {
            return Ok(None);
        }
        let Some(raw_path) = file_path else {
            bail!("an inline comment needs `file_path`");
        };
        let path = browse::normalize_path(raw_path).map_err(|e| anyhow!("{e}"))?;
        if path.is_empty() {
            bail!("an inline comment needs a non-empty `file_path`");
        }
        let line = match line {
            Some(l) if l >= 1 => l,
            Some(_) => bail!("`line` must be 1 or more"),
            None => bail!("an inline comment needs `line`"),
        };
        let side = match side.unwrap_or("new") {
            s @ ("old" | "new") => s.to_string(),
            other => bail!("`side` must be \"old\" or \"new\", not `{other}`"),
        };
        Ok(Some(LineAnchor {
            file_path: path,
            line,
            side,
        }))
    }

    /// All comments on PR `number`, general and inline. Errors when the PR doesn't exist.
    pub fn list_pr_comments(&self, repo: &str, number: u64) -> Result<Vec<IssueComment>> {
        git::validate_repo_name(repo)?;
        self.with_store(|s| {
            s.get_pr(repo, number)?;
            s.list_comments(repo, number)
        })
    }

    /// Comment on PR `number`; with `anchor`, on one line of its diff. Errors when the PR doesn't exist, or when
    /// `anchor` names a file or line the PR's current diff (base...head) doesn't show.
    pub fn add_pr_comment(
        &self,
        repo: &str,
        number: u64,
        author: &str,
        body: &str,
        anchor: Option<&LineAnchor>,
    ) -> Result<IssueComment> {
        git::validate_repo_name(repo)?;
        if body.trim().is_empty() {
            bail!("comment body is empty");
        }
        if let Some(a) = anchor {
            let diff = self.pr_diff(repo, number)?;
            if !diff_lines::diff_shows(&diff, a) {
                bail!(
                    "PR {repo} #{number}'s diff has no {} line {} in `{}`",
                    a.side,
                    a.line,
                    a.file_path
                );
            }
        }
        let comment = self.with_store(|s| {
            s.get_pr(repo, number)?;
            s.add_comment(repo, number, author, body, anchor)
        })?;
        self.emit(
            repo,
            "pr.commented",
            author,
            &json!({
                "number": number,
                "comment_id": comment.id,
                "file_path": comment.file_path,
                "line": comment.line,
                "side": comment.side,
            }),
        );
        Ok(comment)
    }

    /// Apply a known live branch tip `live_sha` to an open `pr`.
    ///
    /// Only writes to SQLite and emits `pr.synchronize` when `live_sha` differs from `pr.head_sha`.
    /// Returns `true` when `pr.head_sha` changed.
    fn apply_live_pr_head(&self, pr: &mut PullRequest, live_sha: &str, actor: &str) -> Result<bool> {
        if !pr.state.eq_ignore_ascii_case("open") || live_sha.is_empty() || live_sha == pr.head_sha {
            return Ok(false);
        }
        let before = std::mem::replace(&mut pr.head_sha, live_sha.to_string());
        let moved = self.with_store(|s| s.update_pr_head_sha(&pr.repo, pr.number, &before, &pr.head_sha))?;
        if moved {
            self.emit(
                &pr.repo,
                "pr.synchronize",
                actor,
                &json!({
                    "number": pr.number,
                    "head": pr.head_branch,
                    "base": pr.base_branch,
                    "before": before,
                    "sha": pr.head_sha,
                }),
            );
        }
        Ok(true)
    }

    /// Make an open PR's `head_sha` follow its head branch in the bare repo.
    ///
    /// Pushes can land via Smart HTTP or straight into the bare repo on disk, so the branch ref is
    /// the source of truth. When the tip moved, persist it and emit `pr.synchronize` so consumers
    /// re-run checks and review at the new head. A missing branch keeps the stored SHA.
    fn refresh_open_pr_head(&self, pr: &mut PullRequest, actor: &str) -> Result<()> {
        if !pr.state.eq_ignore_ascii_case("open") {
            return Ok(());
        }
        let Ok(live_sha) = git::branch_head_sha(&self.forge_dir, &pr.repo, &pr.head_branch) else {
            return Ok(());
        };
        let _ = self.apply_live_pr_head(pr, &live_sha, actor)?;
        Ok(())
    }

    pub fn list_prs(&self, repo: &str, open_only: bool) -> Result<Vec<PullRequest>> {
        git::validate_repo_name(repo)?;
        let mut prs = self.with_store(|s| s.list_prs(repo, open_only))?;
        let heads = if prs.iter().any(|pr| pr.state.eq_ignore_ascii_case("open")) {
            let branches = prs
                .iter()
                .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
                .map(|pr| pr.head_branch.as_str());
            git::resolve_branch_heads(&self.forge_dir, repo, branches).ok()
        } else {
            None
        };
        if let Some(heads) = heads {
            for pr in &mut prs {
                if let Some(live_sha) = heads.get(&pr.head_branch) {
                    let _ = self.apply_live_pr_head(pr, live_sha, "anvil")?;
                }
            }
        }
        Ok(prs)
    }

    /// Refresh `head_sha` on every open PR in `repo` (e.g. right after a push) and return the
    /// PRs whose head moved. Each moved PR emits `pr.synchronize`.
    pub fn sync_pr_heads(&self, repo: &str, actor: &str) -> Result<Vec<PullRequest>> {
        git::validate_repo_name(repo)?;
        let prs = self.with_store(|s| s.list_prs(repo, true))?;
        if prs.is_empty() {
            return Ok(Vec::new());
        }
        let Ok(heads) = git::resolve_branch_heads(&self.forge_dir, repo, prs.iter().map(|pr| pr.head_branch.as_str()))
        else {
            return Ok(Vec::new());
        };
        let mut moved = Vec::new();
        for mut pr in prs {
            if let Some(live_sha) = heads.get(&pr.head_branch) {
                if self.apply_live_pr_head(&mut pr, live_sha, actor)? {
                    moved.push(pr);
                }
            }
        }
        Ok(moved)
    }

    pub fn get_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        git::validate_repo_name(repo)?;
        let mut pr = self.with_store(|s| s.get_pr(repo, number))?;
        self.refresh_open_pr_head(&mut pr, "anvil")?;
        Ok(pr)
    }

    #[allow(clippy::too_many_arguments, reason = "service wrapper mirrors store columns cleanly")]
    pub fn create_pr(
        &self,
        repo: &str,
        issue: Option<u64>,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
        draft: bool,
        actor: &str,
    ) -> Result<PullRequest> {
        git::validate_repo_name(repo)?;
        let head_sha = git::branch_head_sha(&self.forge_dir, repo, head_branch)?;
        let issue = match issue {
            // An explicit link must name a real issue in this repo.
            Some(number) => Some(self.get_issue(repo, number)?.number),
            // A body keyword links the first referenced issue that exists; dangling references are dropped.
            None => extract_issue_refs(body, repo)
                .into_iter()
                .find(|number| self.get_issue(repo, *number).is_ok()),
        };
        let pr =
            self.with_store(|s| s.create_pr(repo, issue, head_branch, base_branch, title, body, &head_sha, draft))?;
        self.emit(
            repo,
            "pr.opened",
            actor,
            &json!({
                "number": pr.number,
                "issue": pr.issue,
                "head": head_branch,
                "base": base_branch,
                "sha": head_sha,
                "draft": pr.draft,
            }),
        );
        Ok(pr)
    }

    /// Acquire an exclusive lock for an existing PR, scoped to the shared database.
    ///
    /// Taking `&PullRequest` requires callers to confirm the PR exists before touching the lock
    /// backend so nonexistent repos or PR numbers never create orphan lock files. Callers must
    /// still revalidate PR state under the acquired lock.
    fn lock_pr(&self, pr: &PullRequest) -> Result<PrLockGuard<'_>> {
        self.pr_locks.lock(&pr.repo, pr.number, self.pr_lock_timeout)
    }

    /// Edit an open PR's `title`, `body`, and/or `draft` status; at least one must be given.
    pub fn update_pr(
        &self,
        repo: &str,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        draft: Option<bool>,
        actor: &str,
    ) -> Result<PullRequest> {
        Self::validate_pr_update(title, body, draft)?;
        git::validate_repo_name(repo)?;
        let existing = self.with_store(|s| s.get_pr(repo, number))?;
        if !existing.state.eq_ignore_ascii_case("open") {
            bail!("PR {repo} #{number} is {}; only open PRs can be edited", existing.state);
        }
        let pr = {
            let _lock = self.lock_pr(&existing)?;
            self.with_store(|s| s.update_pr(repo, number, title, body, draft))?
        };
        self.emit(
            repo,
            "pr.edited",
            actor,
            &json!({
                "number": pr.number,
                "title": title.is_some(),
                "body": body.is_some(),
                "draft": pr.draft,
            }),
        );
        Ok(pr)
    }

    /// Refuse an edit that changes nothing: at least one of `title`, `body`, or `draft` is required.
    pub fn validate_pr_update(title: Option<&str>, body: Option<&str>, draft: Option<bool>) -> Result<()> {
        if title.is_none() && body.is_none() && draft.is_none() {
            bail!("nothing to update: give a title, body, and/or draft");
        }
        Ok(())
    }

    pub fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        let pr = self.get_pr(repo, number)?;
        git::pr_diff(&self.forge_dir, repo, &pr.base_branch, &pr.head_branch)
    }

    pub fn merge_pr(&self, repo: &str, number: u64, allow_main: bool, actor: &str) -> Result<PullRequest> {
        git::validate_repo_name(repo)?;
        let existing = self.with_store(|s| s.get_pr(repo, number))?;
        validate_pr_mergeable(&existing, allow_main)?;
        let (merge_sha, updated) = {
            let lock = self.lock_pr(&existing)?;
            let pr = self.get_pr(repo, number)?;
            validate_pr_mergeable(&pr, allow_main)?;
            let protection = self.get_protection(&pr.repo)?;
            self.verify_required_checks(&pr, &protection.require_checks)?;
            let msg = merge_message(&pr);
            if protection.reject_co_authored_by {
                self.verify_no_ai_coauthors(&pr, &msg)?;
            }
            let active_lock = lock.path().and_then(child_active_pr_lock_env);
            let extra_env: Vec<(&str, &OsStr)> = active_lock
                .as_deref()
                .map_or_default(|val| vec![(ACTIVE_PR_LOCK_ENV, val)]);
            let merge_sha = git::merge_branch(
                &self.forge_dir,
                repo,
                &pr.head_branch,
                &pr.head_sha,
                &pr.base_branch,
                &msg,
                &git::CommitIdentity::from_host(),
                &extra_env,
            )?;
            let updated = self.with_store(|s| s.mark_pr_merged(repo, number, &merge_sha))?;
            (merge_sha, updated)
        };
        self.emit(
            repo,
            "pr.merged",
            actor,
            &json!({ "number": number, "merge_sha": merge_sha, "base": updated.base_branch }),
        );
        Ok(updated)
    }

    /// Fail unless every required check recorded for `pr`'s live `head_sha` is `pass`. Reads stored results only;
    /// nothing is re-run.
    fn verify_required_checks(&self, pr: &PullRequest, required: &[String]) -> Result<()> {
        if required.is_empty() {
            return Ok(());
        }
        let runs = self.list_checks(&pr.repo, &pr.head_sha)?;
        let failing: Vec<String> = required
            .iter()
            .filter_map(|name| match runs.iter().find(|r| &r.name == name) {
                Some(run) if run.state == "pass" => None,
                Some(run) => Some(format!("{name}={}", run.state)),
                None => Some(format!("{name}=missing")),
            })
            .collect();
        if failing.is_empty() {
            return Ok(());
        }
        bail!(
            "refusing to merge PR {} #{}: required checks not passing on head {}: {}",
            pr.repo,
            pr.number,
            pr.head_sha,
            failing.join(", ")
        )
    }

    /// Fail when any commit in `base_branch..head_sha` (or the merge message itself) carries an AI `Co-Authored-By:`
    /// trailer.
    fn verify_no_ai_coauthors(&self, pr: &PullRequest, merge_msg: &str) -> Result<()> {
        if git::has_ai_coauthor(merge_msg) {
            bail!(
                "refusing to merge PR {} #{}: merge message contains an AI Co-Authored-By trailer",
                pr.repo,
                pr.number
            );
        }
        let offending = git::ai_coauthor_commits(&self.forge_dir, &pr.repo, &pr.base_branch, &pr.head_sha)?;
        if offending.is_empty() {
            return Ok(());
        }
        bail!(
            "refusing to merge PR {} #{}: commit(s) {} contain an AI Co-Authored-By trailer",
            pr.repo,
            pr.number,
            offending.join(", ")
        )
    }

    /// Protection settings for `repo`, falling back to the defaults when none are stored. Fails for an unknown repo.
    pub fn get_protection(&self, repo: &str) -> Result<BranchProtection> {
        let _ = self.existing_bare(repo)?;
        Ok(self.with_store(|s| stored_protection(s, repo))?.0)
    }

    /// Whether PR `number` exists in `repo`; `Err` for a bad repo name or a database failure.
    pub fn pr_exists(&self, repo: &str, number: u64) -> Result<bool> {
        git::validate_repo_name(repo)?;
        self.with_store(|s| s.pr_exists(repo, number))
    }

    /// Whether `repo` names an existing bare repo in the forge dir.
    #[must_use]
    pub fn repo_exists(&self, repo: &str) -> bool {
        self.existing_bare(repo).is_ok()
    }

    /// Validate protected branch patterns and required check names without touching anything.
    pub fn validate_protection(branches: &[String], checks: &[String]) -> Result<()> {
        for pattern in branches {
            protect::validate_branch_pattern(pattern)?;
        }
        for name in checks {
            protect::validate_check_name(name)?;
        }
        Ok(())
    }

    /// Replace `repo`'s protected branch patterns, required checks, and/or AI `Co-Authored-By:` rejection (`None`
    /// keeps the current value), persist them, and regenerate the repo's `pre-receive` hook.
    pub fn set_protection(
        &self,
        repo: &str,
        protected_branches: Option<&[String]>,
        require_checks: Option<&[String]>,
        reject_co_authored_by: Option<bool>,
        actor: &str,
    ) -> Result<BranchProtection> {
        let updated = self.update_protection(repo, |row| {
            if let Some(branches) = protected_branches {
                row.branches = branches.to_vec();
            }
            if let Some(checks) = require_checks {
                row.checks = checks.to_vec();
            }
            if let Some(reject) = reject_co_authored_by {
                row.reject_co_authored_by = reject;
            }
        })?;
        self.emit(
            repo,
            "repo.protection",
            actor,
            &json!({
                "protected_branches": updated.protected_branches,
                "require_checks": updated.require_checks,
                "reject_co_authored_by": updated.reject_co_authored_by,
            }),
        );
        Ok(updated)
    }

    /// Mint a new owner promotion/hotfix token for `repo` (replacing any previous one) and return it. Only its
    /// sha256 is stored; pass the token as `ANVIL_OWNER_TOKEN` or `git push -o anvil-owner-token=...`. On failure the
    /// previous token stays valid in both the DB and the hook.
    pub fn rotate_owner_token(&self, repo: &str, actor: &str) -> Result<String> {
        let token = db::mint_token("anvo_")?;
        let hash = db::sha256_hex(&token);
        let _ = self.update_protection(repo, |row| row.owner = Some(hash))?;
        self.emit(repo, "repo.owner_token_rotated", actor, &json!({}));
        Ok(token)
    }

    /// Read-modify-write `repo`'s protection under the store lock, so concurrent updates cannot resurrect a stale
    /// row. The hook is installed from the new settings before they are stored: a failed install leaves the DB as it
    /// was, and a failed store write puts the previous hook back.
    fn update_protection(&self, repo: &str, change: impl FnOnce(&mut ProtectionRow)) -> Result<BranchProtection> {
        let bare = self.existing_bare(repo)?;
        self.with_store(|s| {
            let (current, owner) = stored_protection(s, repo)?;
            let mut row = ProtectionRow {
                branches: current.protected_branches.clone(),
                checks: current.require_checks.clone(),
                owner: owner.clone(),
                reject_co_authored_by: current.reject_co_authored_by,
            };
            change(&mut row);
            Self::validate_protection(&row.branches, &row.checks)?;
            protect::install_hook(&bare, &row.branches, row.owner.as_deref(), row.reject_co_authored_by)?;
            if let Err(err) = s.put_protection(
                repo,
                &row.branches,
                &row.checks,
                row.owner.as_deref(),
                row.reject_co_authored_by,
            ) {
                if let Err(restore) = protect::install_hook(
                    &bare,
                    &current.protected_branches,
                    owner.as_deref(),
                    current.reject_co_authored_by,
                ) {
                    return Err(err.context(format!("restoring the previous hook also failed: {restore:#}")));
                }
                return Err(err);
            }
            Ok(stored_protection(s, repo)?.0)
        })
    }

    /// The bare repo path for `repo`, or an error when it does not exist.
    fn existing_bare(&self, repo: &str) -> Result<PathBuf> {
        let bare = git::bare_path(&self.forge_dir, repo)?;
        if !bare.is_dir() {
            bail!("repo `{repo}` not found");
        }
        Ok(bare)
    }

    /// (Re)write `repo`'s `pre-receive` hook from its stored (or default) protection settings.
    fn install_protection_hook(&self, repo: &str) -> Result<()> {
        let bare = git::bare_path(&self.forge_dir, repo)?;
        self.with_store(|s| {
            let (settings, owner_hash) = stored_protection(s, repo)?;
            protect::install_hook(
                &bare,
                &settings.protected_branches,
                owner_hash.as_deref(),
                settings.reject_co_authored_by,
            )
        })
    }

    /// Install or refresh the protection hook on every bare repo in the forge dir (backfill/reconcile).
    pub fn reconcile_protection(&self) -> Result<Vec<HookReport>> {
        let repos = git::list_bare_repos(&self.forge_dir)?;
        Ok(repos
            .into_iter()
            .map(|r| {
                let res = self.install_protection_hook(&r.name);
                HookReport {
                    repo: r.name,
                    installed: res.is_ok(),
                    error: res.err().map(|e| format!("{e:#}")),
                }
            })
            .collect())
    }

    pub fn list_checks(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>> {
        git::validate_repo_name(repo)?;
        self.with_store(|s| s.list_checks(repo, sha))
    }

    pub fn set_check(
        &self,
        repo: &str,
        sha: &str,
        name: &str,
        state: &str,
        summary: &str,
        actor: &str,
    ) -> Result<CheckRun> {
        git::validate_repo_name(repo)?;
        let run = self.with_store(|s| s.set_check(repo, sha, name, state, summary))?;
        self.emit(
            repo,
            "check.updated",
            actor,
            &json!({ "sha": sha, "name": name, "state": run.state }),
        );
        Ok(run)
    }

    /// Code stats for `git_ref` (the repo's default branch when `None`), cached per resolved commit SHA so repeat
    /// loads skip the tree walk; the commit's check summary is always read live.
    pub fn repo_stats(&self, repo: &str, git_ref: Option<&str>) -> BrowseResult<StatsReport> {
        let (git_ref, commit) = stats::resolve(&self.forge_dir, repo, git_ref)?;
        let cached = self.cached_stats(repo, &commit);
        let hit = cached.is_some();
        let (stats, computed_at) = if let Some(found) = cached {
            found
        } else {
            let st = stats::compute(&self.forge_dir, repo, &commit)?;
            if let Ok(data) = serde_json::to_string(&st) {
                // A failed cache write only costs a recompute on the next load.
                drop(self.with_store(|s| s.put_repo_stats(repo, &commit, STATS_VERSION, &data, STATS_CACHE_PER_REPO)));
            }
            (st, AnvilStore::now_ts())
        };
        let runs = self
            .list_checks(repo, &commit)
            .map_err(|e| BrowseError::Git(e.to_string()))?;
        Ok(StatsReport {
            git_ref,
            cached: hit,
            computed_at,
            stats,
            checks: ChecksSummary::from_runs(runs),
        })
    }

    /// Stats cached for `(repo, commit)` by the current stats version; an unreadable or outdated row is a miss.
    fn cached_stats(&self, repo: &str, commit: &str) -> Option<(RepoStats, i64)> {
        let (data, computed_at) = self
            .with_store(|s| s.get_repo_stats(repo, commit, STATS_VERSION))
            .ok()
            .flatten()?;
        serde_json::from_str(&data).ok().map(|st| (st, computed_at))
    }

    pub fn mirror_push(
        &self,
        repo: &str,
        remote_url: &str,
        branch: &str,
        leak_check: bool,
        actor: &str,
    ) -> Result<String> {
        let sha = git::mirror_push(&self.forge_dir, repo, remote_url, branch, leak_check)?;
        self.emit(
            repo,
            "repo.mirrored",
            actor,
            &json!({ "remote": remote_url, "branch": branch, "sha": sha }),
        );
        Ok(sha)
    }

    pub fn recent_events(&self, repo: Option<&str>, limit: usize) -> Result<Vec<ForgeEvent>> {
        self.with_store(|s| s.recent_events(repo, limit))
    }

    pub fn add_webhook(&self, url: &str, repo: Option<&str>, events: &[String], secret: &str) -> Result<WebhookSub> {
        self.with_store(|s| s.add_webhook(url, repo, events, secret))
    }

    pub fn list_webhooks(&self) -> Result<Vec<WebhookSub>> {
        self.with_store(|s| s.list_webhooks())
    }

    pub fn remove_webhook(&self, id: i64) -> Result<bool> {
        self.with_store(|s| s.remove_webhook(id))
    }

    pub fn create_agent_key(&self, name: &str) -> Result<String> {
        self.with_store(|s| s.create_agent_key(name))
    }

    pub fn verify_agent_key(&self, token: &str) -> Result<Option<String>> {
        self.with_store(|s| s.verify_agent_key(token))
    }

    pub fn list_agent_keys(&self) -> Result<Vec<AgentKeyInfo>> {
        self.with_store(|s| s.list_agent_keys())
    }

    pub fn revoke_agent_key(&self, name: &str) -> Result<bool> {
        self.with_store(|s| s.revoke_agent_key(name))
    }

    pub fn import_from_drover_v1(&self, v1_db: &Path) -> Result<ImportSummary> {
        let data = db::V1ImportData::load(v1_db)?;
        let candidates = data.lockable_pr_keys();
        let deadline = lock_deadline(self.pr_lock_timeout);
        let mut to_probe = self.with_store(|s| s.open_pr_keys_in(&candidates))?;
        loop {
            let gate = self.pr_locks.lock_import_gate(self.pr_lock_timeout, deadline)?;
            if let Some((repo, number)) = self.pr_locks.find_busy_pr(&to_probe)? {
                drop(gate);
                self.pr_locks
                    .wait_pr_unlocked(&repo, number, self.pr_lock_timeout, deadline)?;
                continue;
            }
            match self.with_store(|s| s.apply_drover_v1_import(&data, &to_probe))? {
                db::V1ImportOutcome::Imported(summary) => return Ok(summary),
                db::V1ImportOutcome::NeedPrLocks(missing) => {
                    to_probe.extend(missing);
                }
            }
        }
    }
}

/// Protection fields as stored, edited by [`AnvilService::update_protection`].
struct ProtectionRow {
    branches: Vec<String>,
    checks: Vec<String>,
    owner: Option<String>,
    reject_co_authored_by: bool,
}

/// `repo`'s stored protection and owner token hash, or the defaults when nothing is stored.
fn stored_protection(store: &AnvilStore, repo: &str) -> Result<(BranchProtection, Option<String>)> {
    Ok(store.get_protection(repo)?.unwrap_or_else(|| {
        let defaults = BranchProtection {
            repo: repo.to_string(),
            protected_branches: protect::DEFAULT_PROTECTED.iter().map(ToString::to_string).collect(),
            require_checks: Vec::new(),
            owner_token_set: false,
            reject_co_authored_by: false,
            updated_at: None,
        };
        (defaults, None)
    }))
}

fn validate_pr_mergeable(pr: &PullRequest, allow_main: bool) -> Result<()> {
    if !pr.state.eq_ignore_ascii_case("open") {
        bail!("PR {} #{} is not open (state={})", pr.repo, pr.number, pr.state);
    }
    if pr.draft {
        return Err(anyhow::Error::new(DraftMergeError));
    }
    if !allow_main && matches!(pr.base_branch.as_str(), "main" | "master") {
        bail!(
            "refusing to merge PR #{} directly into `{}` without allow_main",
            pr.number,
            pr.base_branch
        );
    }
    Ok(())
}

fn pr_lock_timeout_err(repo: &str, number: u64, timeout: Duration) -> anyhow::Error {
    anyhow::Error::new(PrLockBusyError {
        target: Some((repo.to_string(), number)),
        detail: format!("timed out after {}ms waiting for PR lock", timeout.as_millis()),
    })
}

fn pr_lock_enclosing_err(repo: &str, number: u64) -> anyhow::Error {
    anyhow::Error::new(PrLockBusyError {
        target: Some((repo.to_string(), number)),
        detail: "lock is already held by an enclosing merge".to_string(),
    })
}

fn import_gate_timeout_err(timeout: Duration) -> anyhow::Error {
    anyhow::Error::new(PrLockBusyError {
        target: None,
        detail: format!("timed out after {}ms waiting for import lock", timeout.as_millis()),
    })
}

fn is_enclosing_pr_lock(lock_path: &Path) -> bool {
    std::env::var_os(ACTIVE_PR_LOCK_ENV).is_some_and(|val| std::env::split_paths(&val).any(|path| path == lock_path))
}

fn child_active_pr_lock_env(lock_path: &Path) -> Option<OsString> {
    let mut paths: Vec<PathBuf> =
        std::env::var_os(ACTIVE_PR_LOCK_ENV).map_or_default(|val| std::env::split_paths(&val).collect());
    if !paths.iter().any(|path| path == lock_path) {
        paths.push(lock_path.to_path_buf());
    }
    std::env::join_paths(paths).ok()
}

#[derive(Default)]
struct MemoryLockState {
    held_prs: HashSet<(u64, String, u64)>,
    import_gates: HashSet<u64>,
}

/// Per-PR in-process lock table used by private and shared in-memory [`AnvilService`] instances.
#[derive(Default)]
struct MemoryPrLocks {
    state: Mutex<MemoryLockState>,
    notify: Condvar,
}

impl MemoryPrLocks {
    fn wait_while(
        &self,
        deadline: Instant,
        mut blocked: impl FnMut(&MemoryLockState) -> bool,
        timeout_err: impl FnOnce() -> anyhow::Error,
    ) -> Result<std::sync::MutexGuard<'_, MemoryLockState>> {
        let mut state = self.state.lock().map_err(|_| anyhow!("PR lock poisoned"))?;
        while blocked(&state) {
            let now = Instant::now();
            if now >= deadline {
                return Err(timeout_err());
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, wait_res) = self
                .notify
                .wait_timeout(state, remaining)
                .map_err(|_| anyhow!("PR lock poisoned"))?;
            state = guard;
            if wait_res.timed_out() && blocked(&state) {
                return Err(timeout_err());
            }
        }
        Ok(state)
    }

    fn lock_until(
        &self,
        db_id: u64,
        repo: &str,
        number: u64,
        timeout: Duration,
        deadline: Instant,
    ) -> Result<MemoryLockGuard<'_>> {
        let key = (db_id, repo.to_string(), number);
        let mut state = self.wait_while(
            deadline,
            |s| s.held_prs.contains(&key) || s.import_gates.contains(&db_id),
            || pr_lock_timeout_err(repo, number, timeout),
        )?;
        state.held_prs.insert(key.clone());
        Ok(MemoryLockGuard { locks: self, key })
    }

    fn lock_import_gate(&self, db_id: u64, timeout: Duration, deadline: Instant) -> Result<MemoryImportGateGuard<'_>> {
        let mut state = self.wait_while(
            deadline,
            |s| s.import_gates.contains(&db_id),
            || import_gate_timeout_err(timeout),
        )?;
        state.import_gates.insert(db_id);
        Ok(MemoryImportGateGuard { locks: self, db_id })
    }

    fn find_busy_pr(&self, db_id: u64, prs: &BTreeSet<(String, u64)>) -> Result<Option<(String, u64)>> {
        let state = self.state.lock().map_err(|_| anyhow!("PR lock poisoned"))?;
        Ok(prs
            .iter()
            .find(|(repo, number)| state.held_prs.contains(&(db_id, repo.clone(), *number)))
            .cloned())
    }

    fn wait_pr_unlocked(
        &self,
        db_id: u64,
        repo: &str,
        number: u64,
        timeout: Duration,
        deadline: Instant,
    ) -> Result<()> {
        let key = (db_id, repo.to_string(), number);
        let _state = self.wait_while(
            deadline,
            |s| s.held_prs.contains(&key),
            || pr_lock_timeout_err(repo, number, timeout),
        )?;
        Ok(())
    }
}

struct MemoryLockGuard<'a> {
    locks: &'a MemoryPrLocks,
    key: (u64, String, u64),
}

impl Drop for MemoryLockGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.locks.state.lock() {
            state.held_prs.remove(&self.key);
            self.locks.notify.notify_all();
        }
    }
}

struct MemoryImportGateGuard<'a> {
    locks: &'a MemoryPrLocks,
    db_id: u64,
}

impl Drop for MemoryImportGateGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.locks.state.lock() {
            state.import_gates.remove(&self.db_id);
            self.locks.notify.notify_all();
        }
    }
}

/// Process-wide per-PR lock table for fileless SQLite stores opened via [`AnvilService::open`],
/// partitioned by each database's process-local identity so distinct in-memory databases never
/// block each other while connections to the same shared in-memory database remain serialized.
static SHARED_MEMORY_LOCKS: LazyLock<MemoryPrLocks> = LazyLock::new(MemoryPrLocks::default);

/// Backing store for per-PR locks, keyed to SQLite's resolved database file rather than `forge_dir`
/// or the caller's raw path spelling.
enum PrLockBackend {
    /// Cross-process lock files under `<canonical_db>.pr-locks/`: per-PR `<repo>/<number>.lock`
    /// plus a single `.import.lock` gate coordinating bulk imports with bounded file descriptors.
    File(PathBuf),
    /// Per-service in-process locks for private [`AnvilService::open_memory`] stores.
    Memory(MemoryPrLocks),
    /// Process-wide in-process locks for fileless SQLite stores opened via [`AnvilService::open`],
    /// keyed by the database's process-local identity.
    SharedMemory(u64),
}

enum PrLockGuard<'a> {
    File { _file: std::fs::File, path: PathBuf },
    Memory { _guard: MemoryLockGuard<'a> },
}

impl PrLockGuard<'_> {
    fn path(&self) -> Option<&Path> {
        match self {
            Self::File { path, .. } => Some(path.as_path()),
            Self::Memory { .. } => None,
        }
    }
}

enum ImportGateGuard<'a> {
    File { _file: std::fs::File },
    Memory { _guard: MemoryImportGateGuard<'a> },
}

fn pr_lock_dir(db_path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
    let mut dir = canonical.into_os_string();
    dir.push(".pr-locks");
    PathBuf::from(dir)
}

fn create_lock_file(path: &Path) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening lock {}", path.display()))
}

fn open_existing_lock_file(path: &Path) -> Result<Option<std::fs::File>> {
    match std::fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("opening lock {}", path.display())),
    }
}

fn poll_file_lock(
    file: &std::fs::File,
    exclusive: bool,
    lock_path: &Path,
    deadline: Instant,
    mut on_would_block: impl FnMut() -> Result<()>,
    timeout_err: impl FnOnce() -> anyhow::Error,
) -> Result<()> {
    let mut backoff = FILE_LOCK_INIT_BACKOFF;
    loop {
        let attempt = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match attempt {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("acquiring lock {}", lock_path.display()));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                on_would_block()?;
                let now = Instant::now();
                if now >= deadline {
                    return Err(timeout_err());
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(backoff.min(remaining));
                backoff = backoff.saturating_mul(2).min(FILE_LOCK_MAX_BACKOFF);
            }
        }
    }
}

fn acquire_file_pr_lock(
    lock_dir: &Path,
    repo: &str,
    number: u64,
    timeout: Duration,
    deadline: Instant,
) -> Result<PrLockGuard<'static>> {
    let repo_dir = lock_dir.join(repo);
    std::fs::create_dir_all(&repo_dir).with_context(|| format!("creating PR lock dir {}", repo_dir.display()))?;
    let lock_path = repo_dir.join(format!("{number}.lock"));
    let file = create_lock_file(&lock_path)?;
    poll_file_lock(
        &file,
        true,
        &lock_path,
        deadline,
        || {
            if is_enclosing_pr_lock(&lock_path) {
                Err(pr_lock_enclosing_err(repo, number))
            } else {
                Ok(())
            }
        },
        || pr_lock_timeout_err(repo, number, timeout),
    )?;
    let guard = PrLockGuard::File {
        _file: file,
        path: lock_path,
    };
    // Fence on the shared import gate so a PR operation that acquired its lock after an import's
    // probe waits for that import's transaction to commit before reading PR state.
    let gate_path = lock_dir.join(IMPORT_GATE_LOCK_FILE);
    if let Some(gate_file) = open_existing_lock_file(&gate_path)? {
        poll_file_lock(
            &gate_file,
            false,
            &gate_path,
            deadline,
            || Ok(()),
            || pr_lock_timeout_err(repo, number, timeout),
        )?;
    }
    Ok(guard)
}

fn acquire_file_import_gate(lock_dir: &Path, timeout: Duration, deadline: Instant) -> Result<ImportGateGuard<'static>> {
    std::fs::create_dir_all(lock_dir).with_context(|| format!("creating PR lock dir {}", lock_dir.display()))?;
    let gate_path = lock_dir.join(IMPORT_GATE_LOCK_FILE);
    let file = create_lock_file(&gate_path)?;
    poll_file_lock(
        &file,
        true,
        &gate_path,
        deadline,
        || Ok(()),
        || import_gate_timeout_err(timeout),
    )?;
    Ok(ImportGateGuard::File { _file: file })
}

fn probe_file_pr_lock(lock_dir: &Path, repo: &str, number: u64) -> Result<bool> {
    let lock_path = lock_dir.join(repo).join(format!("{number}.lock"));
    let Some(file) = open_existing_lock_file(&lock_path)? else {
        return Ok(false);
    };
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(false),
            Err(std::fs::TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("probing PR lock {}", lock_path.display()));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if is_enclosing_pr_lock(&lock_path) {
                    return Err(pr_lock_enclosing_err(repo, number));
                }
                return Ok(true);
            }
        }
    }
}

fn wait_file_pr_unlocked(lock_dir: &Path, repo: &str, number: u64, timeout: Duration, deadline: Instant) -> Result<()> {
    let lock_path = lock_dir.join(repo).join(format!("{number}.lock"));
    let Some(file) = open_existing_lock_file(&lock_path)? else {
        return Ok(());
    };
    poll_file_lock(
        &file,
        true,
        &lock_path,
        deadline,
        || {
            if is_enclosing_pr_lock(&lock_path) {
                Err(pr_lock_enclosing_err(repo, number))
            } else {
                Ok(())
            }
        },
        || pr_lock_timeout_err(repo, number, timeout),
    )
}

impl PrLockBackend {
    fn for_store(store: &AnvilStore) -> Result<Self> {
        Ok(match store.resolved_db_path()? {
            Some(path) => Self::File(pr_lock_dir(&path)),
            None => Self::SharedMemory(store.memory_db_id()?),
        })
    }

    fn lock(&self, repo: &str, number: u64, timeout: Duration) -> Result<PrLockGuard<'_>> {
        self.lock_until(repo, number, timeout, lock_deadline(timeout))
    }

    fn lock_until(&self, repo: &str, number: u64, timeout: Duration, deadline: Instant) -> Result<PrLockGuard<'_>> {
        git::validate_repo_name(repo)?;
        match self {
            Self::Memory(locks) => Ok(PrLockGuard::Memory {
                _guard: locks.lock_until(0, repo, number, timeout, deadline)?,
            }),
            Self::SharedMemory(db_id) => Ok(PrLockGuard::Memory {
                _guard: SHARED_MEMORY_LOCKS.lock_until(*db_id, repo, number, timeout, deadline)?,
            }),
            Self::File(lock_dir) => acquire_file_pr_lock(lock_dir, repo, number, timeout, deadline),
        }
    }

    fn lock_import_gate(&self, timeout: Duration, deadline: Instant) -> Result<ImportGateGuard<'_>> {
        match self {
            Self::Memory(locks) => Ok(ImportGateGuard::Memory {
                _guard: locks.lock_import_gate(0, timeout, deadline)?,
            }),
            Self::SharedMemory(db_id) => Ok(ImportGateGuard::Memory {
                _guard: SHARED_MEMORY_LOCKS.lock_import_gate(*db_id, timeout, deadline)?,
            }),
            Self::File(lock_dir) => acquire_file_import_gate(lock_dir, timeout, deadline),
        }
    }

    fn find_busy_pr(&self, prs: &BTreeSet<(String, u64)>) -> Result<Option<(String, u64)>> {
        for (repo, _) in prs {
            git::validate_repo_name(repo)?;
        }
        match self {
            Self::Memory(locks) => locks.find_busy_pr(0, prs),
            Self::SharedMemory(db_id) => SHARED_MEMORY_LOCKS.find_busy_pr(*db_id, prs),
            Self::File(lock_dir) => {
                for (repo, number) in prs {
                    if probe_file_pr_lock(lock_dir, repo, *number)? {
                        return Ok(Some((repo.clone(), *number)));
                    }
                }
                Ok(None)
            }
        }
    }

    fn wait_pr_unlocked(&self, repo: &str, number: u64, timeout: Duration, deadline: Instant) -> Result<()> {
        git::validate_repo_name(repo)?;
        match self {
            Self::Memory(locks) => locks.wait_pr_unlocked(0, repo, number, timeout, deadline),
            Self::SharedMemory(db_id) => SHARED_MEMORY_LOCKS.wait_pr_unlocked(*db_id, repo, number, timeout, deadline),
            Self::File(lock_dir) => wait_file_pr_unlocked(lock_dir, repo, number, timeout, deadline),
        }
    }
}

fn lock_deadline(timeout: Duration) -> Instant {
    Instant::now() + timeout
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_import_gate_serializes_pr_locks(backend: &PrLockBackend, label: &str) -> Result<()> {
        let short = Duration::from_millis(40);
        let gate = backend.lock_import_gate(short, lock_deadline(short))?;
        let busy = backend
            .lock("demo", 1, short)
            .err()
            .ok_or_else(|| anyhow!("PR lock unexpectedly bypassed active {label} import gate"))?;
        assert!(busy.is::<PrLockBusyError>(), "expected PrLockBusyError, got: {busy:#}");

        drop(gate);
        let pr_lock = backend.lock("demo", 1, short)?;
        let gate2 = backend.lock_import_gate(short, lock_deadline(short))?;
        assert_eq!(
            backend.find_busy_pr(&BTreeSet::from([("demo".to_string(), 1), ("demo".to_string(), 2)]))?,
            Some(("demo".to_string(), 1))
        );
        assert_eq!(backend.find_busy_pr(&BTreeSet::from([("demo".to_string(), 2)]))?, None);
        drop(gate2);
        drop(pr_lock);
        Ok(())
    }

    #[test]
    fn import_gate_blocks_new_file_pr_lock_until_released() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("anvil-gate-file-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let backend = PrLockBackend::File(dir.clone());
        let outcome = assert_import_gate_serializes_pr_locks(&backend, "file");
        drop(std::fs::remove_dir_all(&dir));
        outcome
    }

    #[test]
    fn import_gate_blocks_new_memory_pr_lock_until_released() -> Result<()> {
        let backend = PrLockBackend::Memory(MemoryPrLocks::default());
        assert_import_gate_serializes_pr_locks(&backend, "memory")
    }
}
