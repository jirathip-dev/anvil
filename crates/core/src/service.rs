use crate::db::AnvilStore;
use crate::git;
use crate::model::{
    AgentKeyInfo, CheckRun, ForgeEvent, ImportSummary, Issue, IssueComment, PullRequest, RepoInfo, WebhookSub,
};
use crate::webhook;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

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

pub struct AnvilService {
    pub forge_dir: PathBuf,
    store: Mutex<AnvilStore>,
}

impl AnvilService {
    pub fn open(forge_dir: PathBuf, db_path: &Path) -> Result<Self> {
        let store = AnvilStore::open(db_path)?;
        Ok(Self {
            forge_dir,
            store: Mutex::new(store),
        })
    }

    pub fn open_memory(forge_dir: PathBuf) -> Result<Self> {
        let store = AnvilStore::open_memory()?;
        Ok(Self {
            forge_dir,
            store: Mutex::new(store),
        })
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
        self.with_store(|s| {
            let mut out = Vec::with_capacity(bare.len());
            for b in bare {
                let git::BareRepo {
                    name,
                    path,
                    default_branch,
                    branches,
                } = b;
                let (open_issues, open_prs) = s.repo_counts(&name)?;
                out.push(RepoInfo {
                    name,
                    path: path.display().to_string(),
                    default_branch,
                    branches,
                    open_issues,
                    open_prs,
                });
            }
            Ok(out)
        })
    }

    pub fn create_repo(&self, name: &str, default_branch: &str, actor: &str) -> Result<RepoInfo> {
        let path = git::init_bare_repo(&self.forge_dir, name, default_branch)?;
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
        let comment = self.with_store(|s| s.add_comment(repo, number, author, body))?;
        self.emit(
            repo,
            "issue.commented",
            author,
            &json!({ "number": number, "comment_id": comment.id }),
        );
        Ok(comment)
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
        if live_sha.is_empty() || live_sha == pr.head_sha {
            return Ok(());
        }
        let before = std::mem::replace(&mut pr.head_sha, live_sha);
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
        Ok(())
    }

    pub fn list_prs(&self, repo: &str, open_only: bool) -> Result<Vec<PullRequest>> {
        git::validate_repo_name(repo)?;
        let mut prs = self.with_store(|s| s.list_prs(repo, open_only))?;
        for pr in &mut prs {
            self.refresh_open_pr_head(pr, "anvil")?;
        }
        Ok(prs)
    }

    /// Refresh `head_sha` on every open PR in `repo` (e.g. right after a push) and return the
    /// PRs whose head moved. Each moved PR emits `pr.synchronize`.
    pub fn sync_pr_heads(&self, repo: &str, actor: &str) -> Result<Vec<PullRequest>> {
        git::validate_repo_name(repo)?;
        let prs = self.with_store(|s| s.list_prs(repo, true))?;
        let mut moved = Vec::new();
        for mut pr in prs {
            let before = pr.head_sha.clone();
            self.refresh_open_pr_head(&mut pr, actor)?;
            if pr.head_sha != before {
                moved.push(pr);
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
        let pr = self.with_store(|s| s.create_pr(repo, issue, head_branch, base_branch, title, body, &head_sha))?;
        self.emit(
            repo,
            "pr.opened",
            actor,
            &json!({ "number": pr.number, "issue": pr.issue, "head": head_branch, "base": base_branch, "sha": head_sha }),
        );
        Ok(pr)
    }

    pub fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        let pr = self.get_pr(repo, number)?;
        git::pr_diff(&self.forge_dir, repo, &pr.base_branch, &pr.head_branch)
    }

    pub fn merge_pr(&self, repo: &str, number: u64, allow_main: bool, actor: &str) -> Result<PullRequest> {
        let pr = self.get_pr(repo, number)?;
        if pr.state != "open" {
            bail!("PR {repo} #{number} is not open (state={})", pr.state);
        }
        if !allow_main && matches!(pr.base_branch.as_str(), "main" | "master") {
            bail!(
                "refusing to merge PR #{number} directly into `{}` without allow_main",
                pr.base_branch
            );
        }
        let msg = format!("Merge PR #{}: {}", pr.number, pr.title);
        let merge_sha = git::merge_branch(&self.forge_dir, repo, &pr.head_branch, &pr.base_branch, &msg)?;
        let updated = self.with_store(|s| s.mark_pr_merged(repo, number, &merge_sha))?;
        self.emit(
            repo,
            "pr.merged",
            actor,
            &json!({ "number": number, "merge_sha": merge_sha, "base": updated.base_branch }),
        );
        Ok(updated)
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
        self.with_store(|s| s.import_from_drover_v1(v1_db))
    }
}
