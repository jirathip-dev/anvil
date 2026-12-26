use crate::browse::{BrowseError, BrowseResult};
use crate::db::AnvilStore;
use crate::git;
use crate::model::{
    AgentKeyInfo, BranchProtection, CheckRun, FailingPr, ForgeEvent, HookReport, Issue, IssueComment, LineAnchor,
    PrState, PullRequest, RepoInfo, WebhookSub,
};
use crate::stats::{self, ChecksSummary, RepoStats, StatsReport, STATS_VERSION};
use crate::{browse, db, diff_lines, import, protect, webhook};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

const CLOSING_KEYWORDS: &[&str] = &[
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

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

#[derive(Clone, Copy)]
enum MergeIntent<'a> {
    Ordinary { allow_main: bool },
    Reviewed { expected_head: &'a str },
    Snapshot { head: &'a str, base: &'a str },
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

/// Returned by [`AnvilService::create_pr`] or [`AnvilService::update_pr`] when another open PR already has the same head and base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicatePrError {
    existing: Box<PullRequest>,
}

impl DuplicatePrError {
    pub(crate) fn new(existing: PullRequest) -> Self {
        Self {
            existing: Box::new(existing),
        }
    }
}

impl std::fmt::Display for DuplicatePrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pr = &self.existing;
        write!(
            f,
            "PR {} #{} is already open from `{}` into `{}`",
            pr.repo, pr.number, pr.head_branch, pr.base_branch
        )
    }
}

impl std::error::Error for DuplicatePrError {}

/// Returned by [`AnvilService::update_pr`] or [`AnvilService::merge_pr`] when a PR's lock cannot be acquired within the contention timeout or is already held by an enclosing merge hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrLockBusyError {
    repo: String,
    number: u64,
    detail: String,
}

impl std::fmt::Display for PrLockBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PR {} #{} is busy: {}", self.repo, self.number, self.detail)
    }
}

impl std::error::Error for PrLockBusyError {}

/// New protection settings for a repo; `None` keeps the current value.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProtectionChange<'a> {
    pub protected_branches: Option<&'a [String]>,
    pub require_checks: Option<&'a [String]>,
    pub reject_co_authored_by: Option<bool>,
}

const ISSUE_STATES: [&str; 2] = ["open", "closed"];

pub(crate) fn parse_issue_state(state: &str) -> Result<&'static str> {
    ISSUE_STATES
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(state))
        .ok_or_else(|| anyhow!("issue `state` must be `open` or `closed`, not `{state}`"))
}

const CHECK_STATES: [&str; 3] = ["pending", "pass", "fail"];

fn parse_check_state(state: &str) -> Result<&'static str> {
    CHECK_STATES
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(state))
        .ok_or_else(|| anyhow!("check `state` must be `pending`, `pass` or `fail`, not `{state}`"))
}

pub(crate) fn ensure_issue_title(title: &str) -> Result<()> {
    anyhow::ensure!(!title.trim().is_empty(), "issue `title` must not be blank");
    Ok(())
}

const DEFAULT_PR_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

const ACTIVE_PR_LOCK_ENV: &str = "ANVIL_ACTIVE_PR_LOCK";

const FILE_LOCK_INIT_BACKOFF: Duration = Duration::from_millis(2);
const FILE_LOCK_MAX_BACKOFF: Duration = Duration::from_millis(50);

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

    /// Override the maximum time [`Self::update_pr`] and [`Self::merge_pr`] wait for a contended PR lock.
    #[must_use]
    pub fn with_pr_lock_timeout(mut self, timeout: Duration) -> Self {
        self.pr_lock_timeout = timeout;
        self
    }

    fn with_store<R>(&self, f: impl FnOnce(&mut AnvilStore) -> Result<R>) -> Result<R> {
        let mut guard = self.store.lock().map_err(|_| anyhow!("anvil store lock poisoned"))?;
        f(&mut guard)
    }

    fn with_repo_store<R>(&self, repo: &str, f: impl FnOnce(&mut AnvilStore) -> Result<R>) -> Result<R> {
        let _ = git::bare_path(&self.forge_dir, repo)?;
        self.with_store(f)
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
            "event": kind, "repo": repo, "actor": actor, "ts": AnvilStore::now_ts(), "data": data,
        })
        .to_string();
        for (url, secret) in subs {
            webhook::deliver_async(&url, &secret, kind, payload.clone());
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
                "main"
            } else {
                default_branch
            }
            .into(),
            branches: Vec::new(),
            open_issues: 0,
            open_prs: 0,
        })
    }

    pub fn list_issues(&self, repo: &str, open_only: bool) -> Result<Vec<Issue>> {
        self.with_repo_store(repo, |s| s.list_issues(repo, open_only))
    }

    pub fn get_issue(&self, repo: &str, number: u64) -> Result<Issue> {
        self.with_repo_store(repo, |s| s.get_issue(repo, number))
    }

    /// Import issues, PRs and comments with their original numbers and timestamps, all or nothing. See the public API contracts.
    pub fn import_history(
        &self,
        repo: &str,
        mut req: crate::model::ImportRequest,
        actor: &str,
    ) -> Result<crate::model::ImportSummary> {
        let live_heads = git::resolve_branch_heads(&self.forge_dir, repo, import::open_head_branches(&req))?;
        import::settle_head_shas(&mut req, &live_heads);
        let summary = self.with_repo_store(repo, |s| s.import_history(repo, &req))?;
        self.emit(
            repo,
            "history.imported",
            actor,
            &json!({
                "issues_imported": summary.issues_imported,
                "issues_skipped": summary.issues_skipped,
                "prs_imported": summary.prs_imported,
                "prs_skipped": summary.prs_skipped,
                "comments_imported": summary.comments_imported,
            }),
        );
        Ok(summary)
    }

    /// File an issue. Refuses a blank `title`, and an unknown `repo` with [`git::RepoNotFound`].
    pub fn create_issue(&self, repo: &str, title: &str, body: &str, labels: &[String], actor: &str) -> Result<Issue> {
        ensure_issue_title(title)?;
        let issue = self.with_repo_store(repo, |s| s.create_issue(repo, title, body, labels))?;
        self.emit(
            repo,
            "issue.opened",
            actor,
            &json!({ "number": issue.number, "title": issue.title }),
        );
        Ok(issue)
    }

    /// Edit an issue (`None` keeps the current value). `state` must be `open` or `closed` in any case, and `title` must not be blank.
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
        title.map(ensure_issue_title).transpose()?;
        let state = state.map(parse_issue_state).transpose()?;
        let issue = self.with_repo_store(repo, |s| s.update_issue(repo, number, title, body, state, labels))?;
        self.emit(
            repo,
            "issue.updated",
            actor,
            &json!({ "number": issue.number, "state": issue.state }),
        );
        Ok(issue)
    }

    pub fn list_comments(&self, repo: &str, number: u64) -> Result<Vec<IssueComment>> {
        self.with_repo_store(repo, |s| s.list_comments(repo, number))
    }

    pub fn add_comment(&self, repo: &str, number: u64, author: &str, body: &str) -> Result<IssueComment> {
        let comment = self.with_repo_store(repo, |s| s.add_comment(repo, number, author, body, None))?;
        self.emit(
            repo,
            "issue.commented",
            author,
            &json!({ "number": number, "comment_id": comment.id }),
        );
        Ok(comment)
    }

    /// Build an inline-comment anchor from optional request fields. All absent → `None` (a general comment); otherwise `file_path` and `line` are required and `side` defaults to `"new"`.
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
        self.with_repo_store(repo, |s| {
            s.get_pr(repo, number)?;
            s.list_comments(repo, number)
        })
    }

    /// Comment on PR `number`; with `anchor`, on one line of its diff. Errors when the PR doesn't exist, or when `anchor` names a file or line the PR's current diff (base...head) doesn't show.
    pub fn add_pr_comment(
        &self,
        repo: &str,
        number: u64,
        author: &str,
        body: &str,
        anchor: Option<&LineAnchor>,
    ) -> Result<IssueComment> {
        let _ = git::bare_path(&self.forge_dir, repo)?;
        anyhow::ensure!(!body.trim().is_empty(), "comment body is empty");
        if let Some(a) = anchor {
            let diff = self.pr_diff(repo, number)?;
            anyhow::ensure!(
                diff_lines::diff_shows(&diff, a),
                "PR {repo} #{number}'s diff has no {} line {} in `{}`",
                a.side,
                a.line,
                a.file_path
            );
        }
        let comment = self.with_store(|s| {
            s.get_pr(repo, number)?;
            s.add_comment(repo, number, author, body, anchor)
        })?;
        self.emit(
            repo,
            "pr.commented",
            author,
            &json!({ "number": number, "comment_id": comment.id, "file_path": comment.file_path, "line": comment.line, "side": comment.side }),
        );
        Ok(comment)
    }

    fn apply_live_pr_head(&self, pr: &mut PullRequest, live_sha: &str, actor: &str) -> Result<bool> {
        if !pr.state.eq_ignore_ascii_case("open") || live_sha.is_empty() || live_sha == pr.head_sha {
            return Ok(false);
        }
        let before = std::mem::replace(&mut pr.head_sha, live_sha.to_string());
        if self.with_store(|s| s.update_pr_head_sha(&pr.repo, pr.number, &before, &pr.head_sha))? {
            self.emit(
                &pr.repo,
                "pr.synchronize",
                actor,
                &json!({ "number": pr.number, "head": pr.head_branch, "base": pr.base_branch, "before": before, "sha": pr.head_sha }),
            );
        }
        Ok(true)
    }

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
        let mut prs = self.with_repo_store(repo, |s| s.list_prs(repo, open_only))?;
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
            self.apply_live_pr_heads(&mut prs, &heads)?;
        }
        Ok(prs)
    }

    fn apply_live_pr_heads(&self, prs: &mut [PullRequest], heads: &BTreeMap<String, String>) -> Result<()> {
        for pr in prs {
            if let Some(live_sha) = heads.get(&pr.head_branch) {
                let _ = self.apply_live_pr_head(pr, live_sha, "anvil")?;
            }
        }
        Ok(())
    }

    /// Every open, non-draft PR in any repo with a failed check on its live head, newest `updated_at` first. Fails, naming the repo, when a repo's branches cannot be read.
    pub fn failing_prs(&self) -> Result<Vec<FailingPr>> {
        let mut open = self.with_store(|s| s.open_ready_prs())?;
        for prs in open.chunk_by_mut(|a, b| a.repo == b.repo) {
            let Some(repo) = prs.first().map(|pr| pr.repo.clone()) else {
                continue;
            };
            let branches = prs.iter().map(|pr| pr.head_branch.as_str());
            let heads = git::resolve_branch_heads_strict(&self.forge_dir, &repo, branches)
                .with_context(|| format!("cannot read the open PR branches of repo `{repo}`"))?;
            self.apply_live_pr_heads(prs, &heads)?;
        }
        self.with_store(|s| s.failing_prs())
    }

    /// Refresh `head_sha` on every open PR in `repo` (e.g. right after a push) and return the PRs whose head moved. Each moved PR emits `pr.synchronize`.
    pub fn sync_pr_heads(&self, repo: &str, actor: &str) -> Result<Vec<PullRequest>> {
        let prs = self.with_repo_store(repo, |s| s.list_prs(repo, true))?;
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
        let mut pr = self.with_repo_store(repo, |s| s.get_pr(repo, number))?;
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
        let head_sha = git::branch_head_sha(&self.forge_dir, repo, head_branch)?;
        git::validate_branch_name(base_branch)?;
        let issue = match issue {
            Some(number) => Some(self.get_issue(repo, number)?.number),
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

    fn lock_pr(&self, pr: &PullRequest) -> Result<PrLockGuard<'_>> {
        self.pr_locks.lock(&pr.repo, pr.number, self.pr_lock_timeout)
    }

    /// Edit an open PR's `title`, `body`, and/or `draft` status, or close or reopen it with `state`; at least one must be given.
    #[allow(clippy::too_many_arguments, reason = "service wrapper mirrors store columns cleanly")]
    pub fn update_pr(
        &self,
        repo: &str,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        draft: Option<bool>,
        state: Option<&str>,
        actor: &str,
    ) -> Result<PullRequest> {
        let target = Self::validate_pr_update(title, body, draft, state)?;
        let has_edits = title.is_some() || body.is_some() || draft.is_some();
        let existing = self.with_repo_store(repo, |s| s.get_pr(repo, number))?;
        ensure_pr_editable(&existing, has_edits, target)?;
        let (moved_to, mut pr) = {
            let _lock = self.lock_pr(&existing)?;
            self.with_store(|s| {
                let current = s.get_pr(repo, number)?;
                ensure_pr_editable(&current, has_edits, target)?;
                let moved_to = target.filter(|t| !current.state.eq_ignore_ascii_case(t.as_str()));
                if !has_edits && moved_to.is_none() {
                    return Ok((None, current));
                }
                Ok((moved_to, s.update_pr(repo, number, title, body, draft, target)?))
            })?
        };
        if let Some(state) = moved_to {
            self.emit_pr_state(&pr, state, None, actor);
        }
        if has_edits {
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
        }
        if moved_to == Some(PrState::Open) {
            self.refresh_open_pr_head(&mut pr, actor)?;
        }
        Ok(pr)
    }

    /// Refuse an edit that changes nothing or names an unknown `state`; returns the parsed `state`.
    pub fn validate_pr_update(
        title: Option<&str>,
        body: Option<&str>,
        draft: Option<bool>,
        state: Option<&str>,
    ) -> Result<Option<PrState>> {
        anyhow::ensure!(
            title.is_some() || body.is_some() || draft.is_some() || state.is_some(),
            "nothing to update: give a title, body, draft, and/or state"
        );
        state.map(str::parse).transpose()
    }

    fn emit_pr_state(&self, pr: &PullRequest, state: PrState, duplicate_of: Option<u64>, actor: &str) {
        let kind = match state {
            PrState::Open => "pr.reopened",
            PrState::Closed => "pr.closed",
        };
        let mut data = json!({ "number": pr.number, "head": pr.head_branch, "base": pr.base_branch });
        if let (Some(number), Some(fields)) = (duplicate_of, data.as_object_mut()) {
            fields.insert("duplicate_of".into(), number.into());
        }
        self.emit(&pr.repo, kind, actor, &data);
    }

    fn close_duplicate_prs(&self, merged: &PullRequest, actor: &str) {
        let duplicates = self
            .with_store(|s| s.open_prs_between(&merged.repo, &merged.head_branch, &merged.base_branch))
            .unwrap_or_default();
        for pr in duplicates {
            let closed = self
                .lock_pr(&pr)
                .and_then(|_lock| self.with_store(|s| s.close_open_pr(&pr.repo, pr.number)));
            match closed {
                Ok(true) => self.emit_pr_state(&pr, PrState::Closed, Some(merged.number), actor),
                Ok(false) => {}
                Err(err) => self.emit(
                    &pr.repo,
                    "pr.close_failed",
                    actor,
                    &json!({ "number": pr.number, "duplicate_of": merged.number, "error": format!("{err:#}") }),
                ),
            }
        }
    }

    pub fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        let pr = self.get_pr(repo, number)?;
        git::pr_diff(&self.forge_dir, repo, &pr.base_branch, &pr.head_branch)
    }

    pub fn merge_pr(&self, repo: &str, number: u64, allow_main: bool, actor: &str) -> Result<PullRequest> {
        self.merge_inner(repo, number, actor, MergeIntent::Ordinary { allow_main })
    }

    /// Land only the checked, reviewed head. This path never authorizes a production promotion.
    pub fn merge_reviewed(&self, repo: &str, number: u64, expected_head: &str, actor: &str) -> Result<PullRequest> {
        anyhow::ensure!(
            matches!(expected_head.len(), 40 | 64) && git::is_sha_like(expected_head),
            "expected_head must be a full hexadecimal commit id"
        );
        self.merge_inner(repo, number, actor, MergeIntent::Reviewed { expected_head })
    }

    /// Approve only the named snapshot against the named production commit on this host.
    pub fn merge_snapshot(&self, repo: &str, number: u64, head: &str, base: &str) -> Result<PullRequest> {
        self.merge_inner(repo, number, "cli", MergeIntent::Snapshot { head, base })
    }

    fn merge_inner(&self, repo: &str, number: u64, actor: &str, intent: MergeIntent<'_>) -> Result<PullRequest> {
        let (allow_main, approval) = match intent {
            MergeIntent::Ordinary { allow_main } => (allow_main, None),
            MergeIntent::Reviewed { .. } => (false, None),
            MergeIntent::Snapshot { head, base } => (true, Some((head, base))),
        };
        let existing = self.with_repo_store(repo, |s| s.get_pr(repo, number))?;
        validate_pr_mergeable(&existing, allow_main)?;
        let (merge_sha, updated) = {
            let lock = self.lock_pr(&existing)?;
            let pr = self.get_pr(repo, number)?;
            validate_pr_mergeable(&pr, allow_main)?;
            self.ensure_live_head(&pr)?;
            if let MergeIntent::Reviewed { expected_head } = intent {
                if !pr.head_sha.eq_ignore_ascii_case(expected_head) {
                    return Err(git::HeadChanged.into());
                }
            }
            crate::promotion::authorize(&git::bare_path(&self.forge_dir, repo)?, &pr, approval)?;
            let mut protection = self.get_protection(&pr.repo)?;
            if !matches!(intent, MergeIntent::Ordinary { .. })
                && !protection.require_checks.iter().any(|c| c == "drover/checks")
            {
                protection.require_checks.push("drover/checks".into());
            }
            self.verify_required_checks(&pr, &protection.require_checks)?;
            let msg = merge_message(&pr);
            if protection.reject_co_authored_by {
                self.verify_no_ai_coauthors(&pr, &msg)?;
            }
            let active_lock = lock.path().and_then(child_active_pr_lock_env);
            let mut extra_env: Vec<(&str, &OsStr)> = active_lock
                .as_deref()
                .map_or_default(|val| vec![(ACTIVE_PR_LOCK_ENV, val)]);
            if let Some((_, base)) = approval {
                extra_env.push(("ANVIL_PROMOTION_BASE", OsStr::new(base)));
            }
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
            let updated = self.with_store(|s| s.mark_pr_merged(repo, number, &pr.head_sha, &merge_sha))?;
            (merge_sha, updated)
        };
        self.emit(
            repo,
            "pr.merged",
            actor,
            &json!({ "number": number, "merge_sha": merge_sha, "base": updated.base_branch }),
        );
        self.close_duplicate_prs(&updated, actor);
        Ok(updated)
    }

    fn ensure_live_head(&self, pr: &PullRequest) -> Result<()> {
        let live = git::branch_head_sha(&self.forge_dir, &pr.repo, &pr.head_branch).map_err(|err| {
            anyhow::Error::new(git::HeadChanged)
                .context(format!("head branch `{}` is unavailable: {err:#}", pr.head_branch))
        })?;
        if !live.eq_ignore_ascii_case(&pr.head_sha) {
            return Err(git::HeadChanged.into());
        }
        Ok(())
    }

    fn verify_required_checks(&self, pr: &PullRequest, required: &[String]) -> Result<()> {
        if required.is_empty() {
            return Ok(());
        }
        let runs = self.with_repo_store(&pr.repo, |s| s.list_checks(&pr.repo, &pr.head_sha))?;
        let failing: Vec<String> = required
            .iter()
            .filter_map(|name| match runs.iter().find(|r| &r.name == name) {
                Some(run) if run.state == "pass" => None,
                Some(run) => Some(format!("{name}={}", run.state)),
                None => Some(format!("{name}=missing")),
            })
            .collect();
        anyhow::ensure!(
            failing.is_empty(),
            "refusing to merge PR {} #{}: required checks not passing on head {}: {}",
            pr.repo,
            pr.number,
            pr.head_sha,
            failing.join(", ")
        );
        Ok(())
    }

    fn verify_no_ai_coauthors(&self, pr: &PullRequest, merge_msg: &str) -> Result<()> {
        anyhow::ensure!(
            !git::has_ai_coauthor(merge_msg),
            "refusing to merge PR {} #{}: merge message contains an AI Co-Authored-By trailer",
            pr.repo,
            pr.number
        );
        let offending = git::ai_coauthor_commits(&self.forge_dir, &pr.repo, &pr.base_branch, &pr.head_sha)?;
        anyhow::ensure!(
            offending.is_empty(),
            "refusing to merge PR {} #{}: commit(s) {} contain an AI Co-Authored-By trailer",
            pr.repo,
            pr.number,
            offending.join(", ")
        );
        Ok(())
    }

    /// Protection settings for `repo`, falling back to the defaults when none are stored. Fails for an unknown repo.
    pub fn get_protection(&self, repo: &str) -> Result<BranchProtection> {
        let _ = git::bare_path(&self.forge_dir, repo)?;
        Ok(self.with_store(|s| stored_protection(s, repo))?.0)
    }

    /// Whether PR `number` exists in `repo`; `Err` for a bad repo name or a database failure.
    pub fn pr_exists(&self, repo: &str, number: u64) -> Result<bool> {
        self.with_repo_store(repo, |s| s.pr_exists(repo, number))
    }

    /// Whether `repo` names an existing bare repo in the forge dir.
    #[must_use]
    pub fn repo_exists(&self, repo: &str) -> bool {
        git::bare_path(&self.forge_dir, repo).is_ok()
    }

    /// Validate protected branch patterns and required check names without touching anything.
    pub fn validate_protection(branches: &[String], checks: &[String]) -> Result<()> {
        branches.iter().try_for_each(|p| protect::validate_branch_pattern(p))?;
        checks.iter().try_for_each(|n| protect::validate_check_name(n))
    }

    /// Replace `repo`'s protected branch patterns, required checks, and/or AI `Co-Authored-By:` rejection (`None` keeps the current value), persist them, and regenerate the repo's `pre-receive` hook.
    pub fn set_protection(
        &self,
        repo: &str,
        protected_branches: Option<&[String]>,
        require_checks: Option<&[String]>,
        reject_co_authored_by: Option<bool>,
        actor: &str,
    ) -> Result<BranchProtection> {
        let change = ProtectionChange {
            protected_branches,
            require_checks,
            reject_co_authored_by,
        };
        self.change_protection(repo, &change, actor, |_, _, _| Ok(()))
    }

    /// Like [`Self::set_protection`] for a caller that is not trusted: a change that weakens protection fails with [`protect::WeakeningRefused`] unless `owner_token` is the repo's owner token.
    pub fn set_protection_with_token(
        &self,
        repo: &str,
        change: &ProtectionChange<'_>,
        owner_token: Option<&str>,
        actor: &str,
    ) -> Result<BranchProtection> {
        self.change_protection(repo, change, actor, |prev, next, owner| {
            Ok(protect::authorize_change(prev, next, owner, owner_token)?)
        })
    }

    fn change_protection(
        &self,
        repo: &str,
        change: &ProtectionChange<'_>,
        actor: &str,
        authorize: impl FnOnce(&BranchProtection, &BranchProtection, Option<&str>) -> Result<()>,
    ) -> Result<BranchProtection> {
        let updated = self.update_protection(repo, |p, owner| {
            let prev = p.clone();
            if let Some(branches) = change.protected_branches {
                p.protected_branches = branches.to_vec();
            }
            if let Some(checks) = change.require_checks {
                p.require_checks = checks.to_vec();
            }
            if let Some(reject) = change.reject_co_authored_by {
                p.reject_co_authored_by = reject;
            }
            authorize(&prev, p, owner.as_deref())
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

    /// Mint a new owner promotion/hotfix token for `repo` (replacing any previous one) and return it.
    pub fn rotate_owner_token(&self, repo: &str, actor: &str) -> Result<String> {
        let token = db::mint_token("anvo_")?;
        let hash = db::sha256_hex(&token);
        let _ = self.update_protection(repo, |_, owner| {
            *owner = Some(hash);
            Ok(())
        })?;
        self.emit(repo, "repo.owner_token_rotated", actor, &json!({}));
        Ok(token)
    }

    fn update_protection(
        &self,
        repo: &str,
        change: impl FnOnce(&mut BranchProtection, &mut Option<String>) -> Result<()>,
    ) -> Result<BranchProtection> {
        let bare = git::bare_path(&self.forge_dir, repo)?;
        self.with_store(|s| {
            let mut hook_replaced = false;
            let saved = s.with_write_tx(|| {
                let (mut next, mut owner) = stored_protection(s, repo)?;
                change(&mut next, &mut owner)?;
                Self::validate_protection(&next.protected_branches, &next.require_checks)?;
                protect::install_hook(
                    &bare,
                    &next.protected_branches,
                    owner.as_deref(),
                    next.reject_co_authored_by,
                )?;
                hook_replaced = true;
                s.put_protection(
                    repo,
                    &next.protected_branches,
                    &next.require_checks,
                    owner.as_deref(),
                    next.reject_co_authored_by,
                )?;
                Ok(stored_protection(s, repo)?.0)
            });
            saved.map_err(|err| {
                if !hook_replaced {
                    return err;
                }
                match install_stored_hook(s, &bare, repo) {
                    Ok(()) => err,
                    Err(restore) => err.context(format!("restoring the previous hook also failed: {restore:#}")),
                }
            })
        })
    }

    fn install_protection_hook(&self, repo: &str) -> Result<()> {
        let bare = git::bare_path(&self.forge_dir, repo)?;
        self.with_store(|s| install_stored_hook(s, &bare, repo))
    }

    /// Install or refresh the protection hook on every bare repo in the forge dir (backfill/reconcile).
    pub fn reconcile_protection(&self) -> Result<Vec<HookReport>> {
        Ok(git::list_bare_repos(&self.forge_dir)?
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

    /// Check runs of the commit `sha` names; a full id whose commit git has pruned still finds its stored runs.
    pub fn list_checks(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>> {
        let commit = match browse::Repo::open(&self.forge_dir, repo)?.resolve_commit_id(sha) {
            Err(missing @ BrowseError::NotFound(_)) if matches!(sha.len(), 40 | 64) => {
                let runs = self.with_store(|s| s.list_checks(repo, &sha.to_ascii_lowercase()))?;
                return if runs.is_empty() { Err(missing.into()) } else { Ok(runs) };
            }
            resolved => resolved?,
        };
        self.with_store(|s| s.list_checks(repo, &commit))
    }

    /// Record a check run on the commit `sha` names, stored under its full id; refuses an unknown repo, commit or `state` and then stores nothing.
    pub fn set_check(
        &self,
        repo: &str,
        sha: &str,
        name: &str,
        state: &str,
        summary: &str,
        actor: &str,
    ) -> Result<CheckRun> {
        let git_repo = browse::Repo::open(&self.forge_dir, repo)?;
        let state = parse_check_state(state)?;
        let commit = git_repo.resolve_commit_id(sha)?;
        let run = self.with_store(|s| s.set_check(repo, &commit, name, state, summary))?;
        self.emit(
            repo,
            "check.updated",
            actor,
            &json!({ "sha": run.sha, "name": name, "state": run.state }),
        );
        Ok(run)
    }

    /// Code stats for `git_ref` (the repo's default branch when `None`), cached per resolved commit SHA so repeat loads skip the tree walk; the commit's check summary is always read live.
    pub fn repo_stats(&self, repo: &str, git_ref: Option<&str>) -> BrowseResult<StatsReport> {
        let (git_ref, commit) = stats::resolve(&self.forge_dir, repo, git_ref)?;
        let cached = self.cached_stats(repo, &commit);
        let hit = cached.is_some();
        let (stats, computed_at) = if let Some(found) = cached {
            found
        } else {
            let st = stats::compute(&self.forge_dir, repo, &commit)?;
            if let Ok(data) = serde_json::to_string(&st) {
                drop(self.with_store(|s| s.put_repo_stats(repo, &commit, STATS_VERSION, &data, STATS_CACHE_PER_REPO)));
            }
            (st, AnvilStore::now_ts())
        };
        let runs = self
            .with_repo_store(repo, |s| s.list_checks(repo, &commit))
            .map_err(|e| BrowseError::Git(e.to_string()))?;
        Ok(StatsReport {
            git_ref,
            cached: hit,
            computed_at,
            stats,
            checks: ChecksSummary::from_runs(runs),
        })
    }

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
        webhook::validate_webhook_url(url)?;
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
}

fn install_stored_hook(store: &AnvilStore, bare: &Path, repo: &str) -> Result<()> {
    let (p, owner) = stored_protection(store, repo)?;
    protect::install_hook(bare, &p.protected_branches, owner.as_deref(), p.reject_co_authored_by)
}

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

fn ensure_pr_editable(pr: &PullRequest, has_edits: bool, target: Option<PrState>) -> Result<()> {
    let closed = pr.state.eq_ignore_ascii_case("closed");
    let allowed = pr.state.eq_ignore_ascii_case("open")
        || (closed && (target == Some(PrState::Open) || (target == Some(PrState::Closed) && !has_edits)));
    let rule = if closed || target.is_none() {
        "only open PRs can be edited"
    } else {
        "it cannot be closed or reopened"
    };
    anyhow::ensure!(allowed, "PR {} #{} is {}; {rule}", pr.repo, pr.number, pr.state);
    Ok(())
}

fn validate_pr_mergeable(pr: &PullRequest, allow_main: bool) -> Result<()> {
    if !pr.state.eq_ignore_ascii_case("open") {
        bail!("PR {} #{} is not open (state={})", pr.repo, pr.number, pr.state);
    }
    if pr.draft {
        return Err(anyhow::Error::new(DraftMergeError));
    }
    if !allow_main && protect::is_production_branch(&pr.base_branch) {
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
        repo: repo.to_string(),
        number,
        detail: format!("timed out after {}ms waiting for PR lock", timeout.as_millis()),
    })
}

fn pr_lock_enclosing_err(repo: &str, number: u64) -> anyhow::Error {
    anyhow::Error::new(PrLockBusyError {
        repo: repo.to_string(),
        number,
        detail: "lock is already held by an enclosing merge".to_string(),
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
struct MemoryPrLocks {
    held: Mutex<HashSet<(u64, String, u64)>>,
    notify: Condvar,
}

impl MemoryPrLocks {
    fn lock_until(
        &self,
        db_id: u64,
        repo: &str,
        number: u64,
        timeout: Duration,
        deadline: Instant,
    ) -> Result<MemoryLockGuard<'_>> {
        let key = (db_id, repo.to_string(), number);
        let mut held = self.held.lock().map_err(|_| anyhow!("PR lock poisoned"))?;
        while held.contains(&key) {
            let now = Instant::now();
            if now >= deadline {
                return Err(pr_lock_timeout_err(repo, number, timeout));
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, wait_res) = self
                .notify
                .wait_timeout(held, remaining)
                .map_err(|_| anyhow!("PR lock poisoned"))?;
            held = guard;
            if wait_res.timed_out() && held.contains(&key) {
                return Err(pr_lock_timeout_err(repo, number, timeout));
            }
        }
        held.insert(key.clone());
        Ok(MemoryLockGuard { locks: self, key })
    }
}

struct MemoryLockGuard<'a> {
    locks: &'a MemoryPrLocks,
    key: (u64, String, u64),
}

impl Drop for MemoryLockGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut held) = self.locks.held.lock() {
            held.remove(&self.key);
            self.locks.notify.notify_all();
        }
    }
}

static SHARED_MEMORY_LOCKS: LazyLock<MemoryPrLocks> = LazyLock::new(MemoryPrLocks::default);

enum PrLockBackend {
    File(PathBuf),
    Memory(MemoryPrLocks),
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

fn poll_file_lock(
    file: &std::fs::File,
    lock_path: &Path,
    repo: &str,
    number: u64,
    timeout: Duration,
    deadline: Instant,
) -> Result<()> {
    let mut backoff = FILE_LOCK_INIT_BACKOFF;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::Error(err)) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("acquiring lock {}", lock_path.display()));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if is_enclosing_pr_lock(lock_path) {
                    return Err(pr_lock_enclosing_err(repo, number));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(pr_lock_timeout_err(repo, number, timeout));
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
    poll_file_lock(&file, &lock_path, repo, number, timeout, deadline)?;
    Ok(PrLockGuard::File {
        _file: file,
        path: lock_path,
    })
}

impl PrLockBackend {
    fn for_store(store: &AnvilStore) -> Result<Self> {
        Ok(match store.resolved_db_path()? {
            Some(path) => Self::File(pr_lock_dir(&path)),
            None => Self::SharedMemory(store.memory_db_id()?),
        })
    }

    fn lock(&self, repo: &str, number: u64, timeout: Duration) -> Result<PrLockGuard<'_>> {
        self.lock_until(repo, number, timeout, Instant::now() + timeout)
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
}
