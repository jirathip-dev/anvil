use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoInfo {
    pub name: String,
    pub path: String,
    pub default_branch: String,
    pub branches: Vec<String>,
    pub open_issues: u64,
    pub open_prs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub state: String,
    pub labels: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub closed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueComment {
    pub id: i64,
    pub repo: String,
    pub number: u64,
    pub author: String,
    pub body: String,
    pub created_at: i64,
    /// Repo-relative file a PR diff line comment is anchored to; absent on general comments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    /// 1-based line number in `side` of the diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// `"old"` (base / removed lines) or `"new"` (head / added and context lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
}

/// Where an inline PR diff comment sits: a line of one file on the old or new side of the diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineAnchor {
    pub file_path: String,
    pub line: u64,
    /// `"old"` or `"new"`.
    pub side: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub repo: String,
    pub number: u64,
    pub issue: Option<u64>,
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
    pub head_sha: String,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    pub labels: Vec<String>,
    pub merge_sha: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub merged_at: Option<i64>,
}

/// An open, non-draft PR with at least one failed check on its newest commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailingPr {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
    pub updated_at: i64,
    pub failed_checks: u64,
}

/// A state an edit can move a PR to. `merged` is missing on purpose: only a merge sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Closed,
}

impl PrState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

impl std::str::FromStr for PrState {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> anyhow::Result<Self> {
        [Self::Open, Self::Closed]
            .into_iter()
            .find(|state| raw.eq_ignore_ascii_case(state.as_str()))
            .ok_or_else(|| anyhow::anyhow!("`state` must be \"open\" or \"closed\", not `{raw}`"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub repo: String,
    pub sha: String,
    pub name: String,
    pub state: String,
    pub summary: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForgeEvent {
    pub seq: i64,
    pub ts: i64,
    pub repo: String,
    pub kind: String,
    pub actor: String,
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookSub {
    pub id: i64,
    pub url: String,
    pub repo: Option<String>,
    pub events: Vec<String>,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentKeyInfo {
    pub name: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
}

/// Per-repo branch protection: enforced on push by the bare repo's `pre-receive` hook and on `merge_pr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchProtection {
    pub repo: String,
    /// Branch names or shell globs that reject force-push, deletion and direct pushes.
    pub protected_branches: Vec<String>,
    /// Check names that must be `pass` on the PR's live head SHA before `merge_pr` merges it.
    pub require_checks: Vec<String>,
    /// Whether an owner promotion/hotfix token is configured for direct pushes.
    pub owner_token_set: bool,
    /// Reject pushes and PR merges whose commits contain AI `Co-Authored-By:` trailers.
    #[serde(default)]
    pub reject_co_authored_by: bool,
    /// `None` while the repo still runs on the defaults.
    pub updated_at: Option<i64>,
}

/// Outcome of (re)installing one repo's protection hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookReport {
    pub repo: String,
    pub installed: bool,
    pub error: Option<String>,
}

/// One historical comment imported alongside an issue or pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportComment {
    pub author: String,
    pub body: String,
    pub created_at: i64,
}

/// One historical issue to import with preserved number, state, labels, and timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportIssue {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default = "default_open_state")]
    pub state: String,
    #[serde(default)]
    pub labels: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub closed_at: Option<i64>,
    #[serde(default)]
    pub comments: Vec<ImportComment>,
}

/// One historical pull request to import with preserved number, state, metadata, and timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPr {
    pub number: u64,
    #[serde(default)]
    pub issue: Option<u64>,
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default = "default_open_state")]
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub merge_sha: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub merged_at: Option<i64>,
    #[serde(default)]
    pub comments: Vec<ImportComment>,
}

/// Bulk history import payload accepted by `POST /api/v1/repos/{repo}/import`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRequest {
    #[serde(default)]
    pub issues: Vec<ImportIssue>,
    #[serde(default)]
    pub prs: Vec<ImportPr>,
    #[serde(default)]
    pub skip_existing: bool,
}

/// Counts returned after importing issue and PR history into Anvil.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSummary {
    pub issues_imported: usize,
    pub issues_skipped: usize,
    pub prs_imported: usize,
    pub prs_skipped: usize,
    pub comments_imported: usize,
}

fn default_open_state() -> String {
    "open".into()
}
