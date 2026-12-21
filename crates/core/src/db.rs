use crate::model::{
    AgentKeyInfo, BranchProtection, CheckRun, ForgeEvent, ImportSummary, Issue, IssueComment, LineAnchor, PullRequest,
    WebhookSub,
};
use crate::webhook::hex_encode;
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(2);
const MAX_RETRY_BACKOFF: Duration = Duration::from_millis(50);

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS issues (
  repo TEXT NOT NULL,
  number INTEGER NOT NULL,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  state TEXT NOT NULL,
  labels TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  closed_at INTEGER,
  PRIMARY KEY (repo, number)
);

CREATE TABLE IF NOT EXISTS issue_comments (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  repo TEXT NOT NULL,
  number INTEGER NOT NULL,
  author TEXT NOT NULL,
  body TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_comments_issue ON issue_comments(repo, number);

CREATE TABLE IF NOT EXISTS prs (
  repo TEXT NOT NULL,
  number INTEGER NOT NULL,
  issue INTEGER,
  head_branch TEXT NOT NULL,
  base_branch TEXT NOT NULL,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  head_sha TEXT NOT NULL,
  state TEXT NOT NULL,
  labels TEXT NOT NULL DEFAULT '[]',
  merge_sha TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  merged_at INTEGER,
  draft INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (repo, number)
);
CREATE INDEX IF NOT EXISTS idx_prs_branch ON prs(repo, head_branch);

CREATE TABLE IF NOT EXISTS checks (
  repo TEXT NOT NULL,
  sha TEXT NOT NULL,
  name TEXT NOT NULL,
  state TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (repo, sha, name)
);

CREATE TABLE IF NOT EXISTS events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  ts INTEGER NOT NULL,
  repo TEXT NOT NULL,
  kind TEXT NOT NULL,
  actor TEXT NOT NULL,
  data TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS webhooks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  url TEXT NOT NULL,
  repo TEXT,
  events TEXT NOT NULL DEFAULT '[]',
  secret TEXT NOT NULL DEFAULT '',
  active INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS agent_keys (
  name TEXT PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL,
  revoked_at INTEGER
);

CREATE TABLE IF NOT EXISTS repo_protection (
  repo TEXT PRIMARY KEY,
  protected_branches TEXT NOT NULL,
  require_checks TEXT NOT NULL DEFAULT '[]',
  owner_token_hash TEXT,
  reject_co_authored_by INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS repo_stats (
  repo TEXT NOT NULL,
  sha TEXT NOT NULL,
  version INTEGER NOT NULL,
  data TEXT NOT NULL,
  computed_at INTEGER NOT NULL,
  PRIMARY KEY (repo, sha)
);";

static NEXT_MEMORY_DB_ID: AtomicU64 = AtomicU64::new(1);
static MEMORY_DB_ID_INIT: Mutex<()> = Mutex::new(());

pub struct AnvilStore {
    conn: Connection,
}

impl AnvilStore {
    pub fn open(path: &Path) -> Result<Self> {
        if !path.as_os_str().as_encoded_bytes().starts_with(b"file:") {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).with_context(|| format!("opening anvil db {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    /// SQLite's resolved filesystem path for the `main` database, or `None` for in-memory or temporary databases.
    pub(crate) fn resolved_db_path(&self) -> Result<Option<PathBuf>> {
        if let Some(path) = self.conn.path() {
            return Ok((!path.is_empty()).then(|| PathBuf::from(path)));
        }
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let mut stmt = self.conn.prepare("PRAGMA database_list")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let name: String = row.get(1)?;
                if name == "main" {
                    let path = row
                        .get_ref(2)?
                        .as_bytes_or_null()?
                        .filter(|b| !b.is_empty())
                        .map(|b| PathBuf::from(OsStr::from_bytes(b)));
                    return Ok(path);
                }
            }
        }
        Ok(None)
    }

    /// Process-local identity for a fileless (in-memory or temporary) SQLite database.
    ///
    /// Stored inside the database itself so connections that SQLite resolves to the same shared
    /// in-memory store read the same ID (even across different URI spellings), while independent
    /// shared or private in-memory databases each receive a distinct ID.
    pub(crate) fn memory_db_id(&self) -> Result<u64> {
        let _guard = MEMORY_DB_ID_INIT
            .lock()
            .map_err(|_| anyhow!("memory db id lock poisoned"))?;
        if let Ok(Some(id)) = self
            .conn
            .query_row("SELECT id FROM anvil_memory_lock_id WHERE singleton = 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .optional()
        {
            return u64::try_from(id).map_err(|_| anyhow!("invalid memory db id {id}"));
        }
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS anvil_memory_lock_id (
               singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
               id INTEGER NOT NULL
             );",
        )?;
        let candidate = i64::try_from(NEXT_MEMORY_DB_ID.fetch_add(1, Ordering::Relaxed))
            .map_err(|_| anyhow!("memory db id overflow"))?;
        self.conn.execute(
            "INSERT OR IGNORE INTO anvil_memory_lock_id (singleton, id) VALUES (1, ?1)",
            params![candidate],
        )?;
        let id: i64 = self
            .conn
            .query_row("SELECT id FROM anvil_memory_lock_id WHERE singleton = 1", [], |r| {
                r.get(0)
            })?;
        u64::try_from(id).map_err(|_| anyhow!("invalid memory db id {id}"))
    }

    fn init(conn: Connection) -> Result<Self> {
        Self::init_with_timeout(conn, BUSY_TIMEOUT)
    }

    fn init_with_timeout(mut conn: Connection, busy_timeout: Duration) -> Result<Self> {
        conn.busy_timeout(busy_timeout)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;

        let deadline = lock_deadline(busy_timeout);
        retry_while_busy(&mut conn, deadline, |c| c.execute_batch("PRAGMA journal_mode = WAL;"))?;
        retry_while_busy(&mut conn, deadline, |c| {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(SCHEMA_SQL)?;
            migrate_comment_anchors(&tx)?;
            migrate_prs(&tx)?;
            migrate_repo_protection(&tx)?;
            tx.commit()
        })?;

        conn.busy_timeout(busy_timeout)?;
        Ok(Self { conn })
    }

    /// Cached `stats::RepoStats` JSON for `(repo, sha)` computed by stats `version`, with its compute time.
    pub(crate) fn get_repo_stats(&self, repo: &str, sha: &str, version: u32) -> Result<Option<(String, i64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT data, computed_at FROM repo_stats WHERE repo = ?1 AND sha = ?2 AND version = ?3",
                params![repo, sha, version],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Store stats JSON for `(repo, sha)`, keeping only the `keep` most recently computed commits per repo.
    pub(crate) fn put_repo_stats(&self, repo: &str, sha: &str, version: u32, data: &str, keep: u32) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repo_stats (repo, sha, version, data, computed_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(repo, sha) DO UPDATE SET version = excluded.version, data = excluded.data,
               computed_at = excluded.computed_at",
            params![repo, sha, version, data, Self::now_ts()],
        )?;
        self.conn.execute(
            "DELETE FROM repo_stats WHERE repo = ?1 AND sha NOT IN (
               SELECT sha FROM repo_stats WHERE repo = ?1 ORDER BY computed_at DESC, rowid DESC LIMIT ?2)",
            params![repo, keep],
        )?;
        Ok(())
    }

    #[must_use]
    pub fn now_ts() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }

    pub fn log_event(&self, repo: &str, kind: &str, actor: &str, data: &Value) -> Result<i64> {
        let ts = Self::now_ts();
        let raw = serde_json::to_string(data)?;
        self.conn.execute(
            "INSERT INTO events (ts, repo, kind, actor, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![ts, repo, kind, actor, raw],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn recent_events(&self, repo: Option<&str>, limit: usize) -> Result<Vec<ForgeEvent>> {
        let lim = i64::try_from(limit.min(500)).unwrap_or(100);
        let mut out = Vec::new();
        if let Some(r) = repo {
            let mut stmt = self.conn.prepare(
                "SELECT seq, ts, repo, kind, actor, data FROM events WHERE repo = ?1 ORDER BY seq DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![r, lim], row_to_event)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT seq, ts, repo, kind, actor, data FROM events ORDER BY seq DESC LIMIT ?1")?;
            let rows = stmt.query_map(params![lim], row_to_event)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    fn next_number(&self, repo: &str) -> Result<u64> {
        let max_i: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(number), 0) FROM issues WHERE repo = ?1",
            params![repo],
            |r| r.get(0),
        )?;
        let max_p: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(number), 0) FROM prs WHERE repo = ?1",
            params![repo],
            |r| r.get(0),
        )?;
        Ok(u64::try_from(max_i.max(max_p) + 1).unwrap_or(1))
    }

    pub fn repo_counts(&self, repo: &str) -> Result<(u64, u64)> {
        let open_issues: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM issues WHERE repo = ?1 AND LOWER(state) = 'open'",
            params![repo],
            |r| r.get(0),
        )?;
        let open_prs: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM prs WHERE repo = ?1 AND LOWER(state) = 'open'",
            params![repo],
            |r| r.get(0),
        )?;
        Ok((
            u64::try_from(open_issues).unwrap_or(0),
            u64::try_from(open_prs).unwrap_or(0),
        ))
    }

    /// Return `(open_issues, open_prs)` for every repo that has at least one open issue or PR,
    /// using a single grouped SQL query instead of N per-repo round-trips.
    pub(crate) fn all_repo_counts(&self) -> Result<HashMap<String, (u64, u64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT repo, SUM(open_issues), SUM(open_prs)
             FROM (
                 SELECT repo, COUNT(*) AS open_issues, 0 AS open_prs
                 FROM issues
                 WHERE LOWER(state) = 'open'
                 GROUP BY repo
                 UNION ALL
                 SELECT repo, 0 AS open_issues, COUNT(*) AS open_prs
                 FROM prs
                 WHERE LOWER(state) = 'open'
                 GROUP BY repo
             )
             GROUP BY repo",
        )?;
        let rows = stmt.query_map([], |r| {
            let repo: String = r.get(0)?;
            let open_issues: i64 = r.get(1)?;
            let open_prs: i64 = r.get(2)?;
            Ok((
                repo,
                (
                    u64::try_from(open_issues).unwrap_or(0),
                    u64::try_from(open_prs).unwrap_or(0),
                ),
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (repo, counts) = row?;
            out.insert(repo, counts);
        }
        Ok(out)
    }

    pub fn list_issues(&self, repo: &str, open_only: bool) -> Result<Vec<Issue>> {
        let sql = if open_only {
            "SELECT repo, number, title, body, state, labels, created_at, updated_at, closed_at
             FROM issues WHERE repo = ?1 AND LOWER(state) = 'open' ORDER BY number DESC"
        } else {
            "SELECT repo, number, title, body, state, labels, created_at, updated_at, closed_at
             FROM issues WHERE repo = ?1 ORDER BY number DESC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![repo], row_to_issue)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_issue(&self, repo: &str, number: u64) -> Result<Issue> {
        self.conn
            .query_row(
                "SELECT repo, number, title, body, state, labels, created_at, updated_at, closed_at
                 FROM issues WHERE repo = ?1 AND number = ?2",
                params![repo, i64::try_from(number)?],
                row_to_issue,
            )
            .optional()?
            .ok_or_else(|| anyhow!("issue {repo} #{number} not found"))
    }

    pub fn create_issue(&self, repo: &str, title: &str, body: &str, labels: &[String]) -> Result<Issue> {
        let number = self.next_number(repo)?;
        let now = Self::now_ts();
        let labels_json = serde_json::to_string(labels)?;
        self.conn.execute(
            "INSERT INTO issues (repo, number, title, body, state, labels, created_at, updated_at, closed_at)
             VALUES (?1, ?2, ?3, ?4, 'open', ?5, ?6, ?6, NULL)",
            params![repo, i64::try_from(number)?, title, body, labels_json, now],
        )?;
        self.get_issue(repo, number)
    }

    pub fn update_issue(
        &self,
        repo: &str,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        state: Option<&str>,
        labels: Option<&[String]>,
    ) -> Result<Issue> {
        let cur = self.get_issue(repo, number)?;
        let now = Self::now_ts();
        let new_title = title.unwrap_or(&cur.title);
        let new_body = body.unwrap_or(&cur.body);
        let new_state = state.map(str::to_lowercase).unwrap_or(cur.state);
        let new_labels = labels
            .map(serde_json::to_string)
            .transpose()?
            .unwrap_or(serde_json::to_string(&cur.labels)?);
        let closed_at = if new_state == "closed" {
            cur.closed_at.or(Some(now))
        } else {
            None
        };
        self.conn.execute(
            "UPDATE issues SET title = ?1, body = ?2, state = ?3, labels = ?4, updated_at = ?5, closed_at = ?6
             WHERE repo = ?7 AND number = ?8",
            params![
                new_title,
                new_body,
                new_state,
                new_labels,
                now,
                closed_at,
                repo,
                i64::try_from(number)?
            ],
        )?;
        self.get_issue(repo, number)
    }

    pub fn list_comments(&self, repo: &str, number: u64) -> Result<Vec<IssueComment>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, repo, number, author, body, created_at, file_path, line, side
             FROM issue_comments WHERE repo = ?1 AND number = ?2 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![repo, i64::try_from(number)?], |r| {
            let line: Option<i64> = r.get(7)?;
            Ok(IssueComment {
                id: r.get(0)?,
                repo: r.get(1)?,
                number: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                author: r.get(3)?,
                body: r.get(4)?,
                created_at: r.get(5)?,
                file_path: r.get(6)?,
                line: line.and_then(|l| u64::try_from(l).ok()),
                side: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Add a general comment, or with `anchor` an inline comment on one diff line (`anchor` is validated by the
    /// caller).
    pub fn add_comment(
        &self,
        repo: &str,
        number: u64,
        author: &str,
        body: &str,
        anchor: Option<&LineAnchor>,
    ) -> Result<IssueComment> {
        let now = Self::now_ts();
        let line = anchor.map(|a| i64::try_from(a.line)).transpose()?;
        self.conn.execute(
            "INSERT INTO issue_comments (repo, number, author, body, created_at, file_path, line, side)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                repo,
                i64::try_from(number)?,
                author,
                body,
                now,
                anchor.map(|a| a.file_path.as_str()),
                line,
                anchor.map(|a| a.side.as_str()),
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(IssueComment {
            id,
            repo: repo.to_string(),
            number,
            author: author.to_string(),
            body: body.to_string(),
            created_at: now,
            file_path: anchor.map(|a| a.file_path.clone()),
            line: anchor.map(|a| a.line),
            side: anchor.map(|a| a.side.clone()),
        })
    }

    pub fn list_prs(&self, repo: &str, open_only: bool) -> Result<Vec<PullRequest>> {
        let sql = if open_only {
            "SELECT repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at, draft
             FROM prs WHERE repo = ?1 AND LOWER(state) = 'open' ORDER BY number DESC"
        } else {
            "SELECT repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at, draft
             FROM prs WHERE repo = ?1 ORDER BY number DESC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![repo], row_to_pr)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Whether PR `number` exists in `repo`; `Err` only for database failures.
    pub fn pr_exists(&self, repo: &str, number: u64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM prs WHERE repo = ?1 AND number = ?2",
                params![repo, i64::try_from(number)?],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn get_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        self.conn
            .query_row(
                "SELECT repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at, draft
                 FROM prs WHERE repo = ?1 AND number = ?2",
                params![repo, i64::try_from(number)?],
                row_to_pr,
            )
            .optional()?
            .ok_or_else(|| anyhow!("PR {repo} #{number} not found"))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "PR insert takes all normalized metadata columns directly"
    )]
    pub fn create_pr(
        &self,
        repo: &str,
        issue: Option<u64>,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
        head_sha: &str,
        draft: bool,
    ) -> Result<PullRequest> {
        let number = self.next_number(repo)?;
        let now = Self::now_ts();
        self.conn.execute(
            "INSERT INTO prs (repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at, draft)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', '[]', NULL, ?9, ?9, NULL, ?10)",
            params![
                repo,
                i64::try_from(number)?,
                issue.map(i64::try_from).transpose()?,
                head_branch,
                base_branch,
                title,
                body,
                head_sha,
                now,
                i64::from(draft)
            ],
        )?;
        self.get_pr(repo, number)
    }

    /// Replace an open PR's `title`, `body`, and/or `draft` status, leaving a `None` field as it was.
    ///
    /// The state check and the write are one conditional `UPDATE`, so a PR merged or closed
    /// concurrently can't be edited. Errors if the PR does not exist or is not open.
    pub(crate) fn update_pr(
        &self,
        repo: &str,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        draft: Option<bool>,
    ) -> Result<PullRequest> {
        let draft_int = draft.map(i64::from);
        let changed = self.conn.execute(
            "UPDATE prs SET title = COALESCE(?1, title), body = COALESCE(?2, body), draft = COALESCE(?3, draft), updated_at = ?4
             WHERE repo = ?5 AND number = ?6 AND LOWER(state) = 'open'",
            params![title, body, draft_int, Self::now_ts(), repo, i64::try_from(number)?],
        )?;
        if changed == 0 {
            let cur = self.get_pr(repo, number)?;
            return Err(anyhow!(
                "PR {repo} #{number} is {}; only open PRs can be edited",
                cur.state
            ));
        }
        self.get_pr(repo, number)
    }

    /// Compare-and-swap an open PR's `head_sha` from `old_sha` to `new_sha`.
    ///
    /// Returns `true` only for the caller that actually moved the row, so concurrent readers
    /// that notice the same branch move emit a single `pr.synchronize` event.
    pub(crate) fn update_pr_head_sha(&self, repo: &str, number: u64, old_sha: &str, new_sha: &str) -> Result<bool> {
        let now = Self::now_ts();
        let changed = self.conn.execute(
            "UPDATE prs SET head_sha = ?1, updated_at = ?2
             WHERE repo = ?3 AND number = ?4 AND head_sha = ?5 AND LOWER(state) = 'open'",
            params![new_sha, now, repo, i64::try_from(number)?, old_sha],
        )?;
        Ok(changed > 0)
    }

    /// Mark an open, non-draft PR as merged.
    ///
    /// The state and draft checks and the write are one conditional `UPDATE`, so a PR that is not
    /// open or is marked draft can never be recorded as merged.
    pub(crate) fn mark_pr_merged(&self, repo: &str, number: u64, merge_sha: &str) -> Result<PullRequest> {
        let now = Self::now_ts();
        let changed = self.conn.execute(
            "UPDATE prs SET state = 'merged', merge_sha = ?1, merged_at = ?2, updated_at = ?2
             WHERE repo = ?3 AND number = ?4 AND LOWER(state) = 'open' AND draft = 0",
            params![merge_sha, now, repo, i64::try_from(number)?],
        )?;
        if changed == 0 {
            let cur = self.get_pr(repo, number)?;
            if !cur.state.eq_ignore_ascii_case("open") {
                return Err(anyhow!("PR {repo} #{number} is not open (state={})", cur.state));
            }
            if cur.draft {
                return Err(anyhow::Error::new(crate::service::DraftMergeError));
            }
            return Err(anyhow!("PR {repo} #{number} could not be marked merged"));
        }
        self.get_pr(repo, number)
    }

    pub fn list_checks(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>> {
        let mut stmt = self.conn.prepare(
            "SELECT repo, sha, name, state, summary, updated_at FROM checks WHERE repo = ?1 AND sha = ?2 ORDER BY name ASC",
        )?;
        let rows = stmt.query_map(params![repo, sha], |r| {
            Ok(CheckRun {
                repo: r.get(0)?,
                sha: r.get(1)?,
                name: r.get(2)?,
                state: r.get(3)?,
                summary: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn set_check(&self, repo: &str, sha: &str, name: &str, state: &str, summary: &str) -> Result<CheckRun> {
        let now = Self::now_ts();
        self.conn.execute(
            "INSERT INTO checks (repo, sha, name, state, summary, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(repo, sha, name) DO UPDATE SET state = excluded.state, summary = excluded.summary, updated_at = excluded.updated_at",
            params![repo, sha, name, state.to_lowercase(), summary, now],
        )?;
        Ok(CheckRun {
            repo: repo.to_string(),
            sha: sha.to_string(),
            name: name.to_string(),
            state: state.to_lowercase(),
            summary: summary.to_string(),
            updated_at: now,
        })
    }

    pub fn add_webhook(&self, url: &str, repo: Option<&str>, events: &[String], secret: &str) -> Result<WebhookSub> {
        let evs = serde_json::to_string(events)?;
        self.conn.execute(
            "INSERT INTO webhooks (url, repo, events, secret, active) VALUES (?1, ?2, ?3, ?4, 1)",
            params![url, repo, evs, secret],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(WebhookSub {
            id,
            url: url.to_string(),
            repo: repo.map(ToString::to_string),
            events: events.to_vec(),
            active: true,
        })
    }

    pub fn list_webhooks(&self) -> Result<Vec<WebhookSub>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, url, repo, events, active FROM webhooks ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            let ev_raw: String = r.get(3)?;
            let events: Vec<String> = serde_json::from_str(&ev_raw).unwrap_or_default();
            Ok(WebhookSub {
                id: r.get(0)?,
                url: r.get(1)?,
                repo: r.get(2)?,
                events,
                active: r.get::<_, i64>(4)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn matching_webhooks(&self, repo: &str, event: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT url, secret, repo, events FROM webhooks WHERE active = 1")?;
        let rows = stmt.query_map([], |r| {
            let url: String = r.get(0)?;
            let secret: String = r.get(1)?;
            let sub_repo: Option<String> = r.get(2)?;
            let ev_raw: String = r.get(3)?;
            Ok((url, secret, sub_repo, ev_raw))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (url, secret, sub_repo, ev_raw) = row?;
            if let Some(sr) = sub_repo {
                if sr != repo {
                    continue;
                }
            }
            let events: Vec<String> = serde_json::from_str(&ev_raw).unwrap_or_default();
            if events.is_empty() || events.iter().any(|e| e == "*" || e == event) {
                out.push((url, secret));
            }
        }
        Ok(out)
    }

    pub fn remove_webhook(&self, id: i64) -> Result<bool> {
        let n = self.conn.execute("DELETE FROM webhooks WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    pub fn create_agent_key(&self, name: &str) -> Result<String> {
        let now = Self::now_ts();
        let raw_token = mint_token("anv_")?;
        let hash = sha256_hex(&raw_token);
        self.conn.execute(
            "INSERT INTO agent_keys (name, token_hash, created_at, revoked_at)
             VALUES (?1, ?2, ?3, NULL)
             ON CONFLICT(name) DO UPDATE SET token_hash = excluded.token_hash, created_at = excluded.created_at, revoked_at = NULL",
            params![name, hash, now],
        )?;
        Ok(raw_token)
    }

    pub fn verify_agent_key(&self, token: &str) -> Result<Option<String>> {
        let hash = sha256_hex(token);
        let res = self
            .conn
            .query_row(
                "SELECT name FROM agent_keys WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![hash],
                |r| r.get(0),
            )
            .optional()?;
        Ok(res)
    }

    pub fn list_agent_keys(&self) -> Result<Vec<AgentKeyInfo>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, created_at, revoked_at FROM agent_keys ORDER BY name ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok(AgentKeyInfo {
                name: r.get(0)?,
                created_at: r.get(1)?,
                revoked_at: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn revoke_agent_key(&self, name: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE agent_keys SET revoked_at = ?1 WHERE name = ?2 AND revoked_at IS NULL",
            params![Self::now_ts(), name],
        )?;
        Ok(n > 0)
    }

    /// Stored protection for `repo` and its owner token hash, or `None` when the repo runs on defaults.
    pub(crate) fn get_protection(&self, repo: &str) -> Result<Option<(BranchProtection, Option<String>)>> {
        let row = self
            .conn
            .query_row(
                "SELECT protected_branches, require_checks, owner_token_hash, reject_co_authored_by, updated_at
                 FROM repo_protection WHERE repo = ?1",
                params![repo],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((branches, checks, owner_token_hash, reject_co_authored_by, updated_at)) = row else {
            return Ok(None);
        };
        let protection = BranchProtection {
            repo: repo.to_string(),
            protected_branches: serde_json::from_str(&branches).context("corrupt protected_branches")?,
            require_checks: serde_json::from_str(&checks).context("corrupt require_checks")?,
            owner_token_set: owner_token_hash.is_some(),
            reject_co_authored_by: reject_co_authored_by != 0,
            updated_at: Some(updated_at),
        };
        Ok(Some((protection, owner_token_hash)))
    }

    /// Upsert `repo`'s protection settings and owner token hash.
    pub(crate) fn put_protection(
        &self,
        repo: &str,
        branches: &[String],
        checks: &[String],
        owner_token_hash: Option<&str>,
        reject_co_authored_by: bool,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repo_protection (repo, protected_branches, require_checks, owner_token_hash, reject_co_authored_by, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(repo) DO UPDATE SET protected_branches = excluded.protected_branches,
               require_checks = excluded.require_checks, owner_token_hash = excluded.owner_token_hash,
               reject_co_authored_by = excluded.reject_co_authored_by, updated_at = excluded.updated_at",
            params![
                repo,
                serde_json::to_string(branches)?,
                serde_json::to_string(checks)?,
                owner_token_hash,
                i64::from(reject_co_authored_by),
                Self::now_ts()
            ],
        )?;
        Ok(())
    }

    /// Subset of `candidates` that currently exist in `prs` with `LOWER(state) = 'open'`.
    pub(crate) fn open_pr_keys_in(&self, candidates: &BTreeSet<(String, u64)>) -> Result<BTreeSet<(String, u64)>> {
        if candidates.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut stmt = self
            .conn
            .prepare("SELECT 1 FROM prs WHERE repo = ?1 AND number = ?2 AND LOWER(state) = 'open'")?;
        let mut open = BTreeSet::new();
        for (repo, number) in candidates {
            let num = i64::try_from(*number)?;
            if stmt.query_row(params![repo, num], |_| Ok(())).optional()?.is_some() {
                open.insert((repo.clone(), *number));
            }
        }
        Ok(open)
    }

    /// Apply a pre-loaded Drover v1 snapshot inside one `BEGIN IMMEDIATE` transaction.
    ///
    /// Returns [`V1ImportOutcome::NeedPrLocks`] without writing anything if any PR in `data`
    /// currently exists as `open` in Anvil without its lock in `held_locks`, so the caller can
    /// acquire the missing per-PR locks and retry. Re-importing preserves existing Anvil-only
    /// columns (such as PR `draft` status and inline comment anchors) and refuses to mark an
    /// existing draft PR merged or overwrite an already-merged PR with conflicting state/SHA.
    pub(crate) fn apply_drover_v1_import(
        &mut self,
        data: &V1ImportData,
        held_locks: &BTreeSet<(String, u64)>,
    ) -> Result<V1ImportOutcome> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let missing = unlocked_open_prs(&tx, &data.prs, held_locks)?;
        if !missing.is_empty() {
            return Ok(V1ImportOutcome::NeedPrLocks(missing));
        }
        let issues = apply_v1_issues(&tx, &data.issues)?;
        let comments = apply_v1_comments(&tx, &data.comments)?;
        let prs = apply_v1_prs(&tx, &data.prs)?;
        tx.commit()?;
        Ok(V1ImportOutcome::Imported(ImportSummary { issues, comments, prs }))
    }
}

pub(crate) enum V1ImportOutcome {
    Imported(ImportSummary),
    NeedPrLocks(BTreeSet<(String, u64)>),
}

pub(crate) struct V1ImportData {
    issues: Vec<V1IssueRow>,
    comments: Vec<V1CommentRow>,
    prs: Vec<V1PrRow>,
}

impl V1ImportData {
    /// Load issues, comments, and PRs from a Drover v1 SQLite `state.db` in one read transaction.
    pub(crate) fn load(v1_db: &Path) -> Result<Self> {
        let mut src = Connection::open(v1_db).with_context(|| format!("opening v1 state db {}", v1_db.display()))?;
        let tx = src.transaction()?;
        let issues = read_v1_issues(&tx)?;
        let comments = read_v1_comments(&tx)?;
        let prs = read_v1_prs(&tx)?;
        Ok(Self { issues, comments, prs })
    }

    /// Valid `(repo, number)` PR keys touched by this import, sorted in canonical lock order.
    pub(crate) fn lockable_pr_keys(&self) -> BTreeSet<(String, u64)> {
        self.prs.iter().filter_map(V1PrRow::lock_key).collect()
    }
}

struct V1IssueRow {
    fleet: String,
    number: i64,
    title: String,
    body: String,
    state: String,
    labels: String,
    created: i64,
    updated: i64,
    closed: Option<i64>,
}

struct V1CommentRow {
    id: i64,
    fleet: String,
    number: i64,
    author: String,
    body: String,
    at: i64,
}

struct V1PrRow {
    fleet: String,
    number: i64,
    issue: Option<i64>,
    branch: String,
    base: String,
    title: String,
    body: String,
    head_sha: String,
    state: String,
    labels: String,
    merge_sha: Option<String>,
    created: i64,
    updated: i64,
    merged: Option<i64>,
}

impl V1PrRow {
    fn lock_key(&self) -> Option<(String, u64)> {
        let repo = map_v1_fleet(&self.fleet);
        crate::git::validate_repo_name(repo).ok()?;
        let number = u64::try_from(self.number).ok()?;
        Some((repo.to_string(), number))
    }
}

fn read_v1_issues(src: &Connection) -> Result<Vec<V1IssueRow>> {
    let mut stmt =
        src.prepare("SELECT fleet, number, title, body, state, labels, created, updated, closed FROM issues")?;
    let rows = stmt.query_map([], |r| {
        Ok(V1IssueRow {
            fleet: r.get(0)?,
            number: r.get(1)?,
            title: r.get(2)?,
            body: r.get(3)?,
            state: r.get(4)?,
            labels: r.get(5)?,
            created: r.get(6)?,
            updated: r.get(7)?,
            closed: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn read_v1_comments(src: &Connection) -> Result<Vec<V1CommentRow>> {
    let mut stmt = src.prepare("SELECT id, fleet, number, author, body, at FROM issue_comments")?;
    let rows = stmt.query_map([], |r| {
        Ok(V1CommentRow {
            id: r.get(0)?,
            fleet: r.get(1)?,
            number: r.get(2)?,
            author: r.get(3)?,
            body: r.get(4)?,
            at: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn read_v1_prs(src: &Connection) -> Result<Vec<V1PrRow>> {
    let mut stmt = src.prepare(
        "SELECT fleet, number, issue, branch, base, title, body, head_sha, state, labels, merge_sha, created, updated, merged FROM prs",
    )?;
    let rows = stmt.query_map([], row_to_v1_pr)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn unlocked_open_prs(
    tx: &rusqlite::Transaction<'_>,
    prs: &[V1PrRow],
    held_locks: &BTreeSet<(String, u64)>,
) -> Result<BTreeSet<(String, u64)>> {
    let mut stmt = tx.prepare("SELECT 1 FROM prs WHERE repo = ?1 AND number = ?2 AND LOWER(state) = 'open'")?;
    let mut missing = BTreeSet::new();
    for pr in prs {
        let Some(key) = pr.lock_key() else {
            continue;
        };
        if held_locks.contains(&key) || missing.contains(&key) {
            continue;
        }
        if stmt
            .query_row(params![&key.0, pr.number], |_| Ok(()))
            .optional()?
            .is_some()
        {
            missing.insert(key);
        }
    }
    Ok(missing)
}

fn apply_v1_issues(tx: &rusqlite::Transaction<'_>, issues: &[V1IssueRow]) -> Result<usize> {
    for issue in issues {
        let repo = map_v1_fleet(&issue.fleet);
        tx.execute(
            "INSERT INTO issues (repo, number, title, body, state, labels, created_at, updated_at, closed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(repo, number) DO UPDATE SET
               title = excluded.title,
               body = excluded.body,
               state = excluded.state,
               labels = excluded.labels,
               created_at = excluded.created_at,
               updated_at = excluded.updated_at,
               closed_at = excluded.closed_at",
            params![
                repo,
                issue.number,
                issue.title,
                issue.body,
                issue.state.to_lowercase(),
                issue.labels,
                issue.created,
                issue.updated,
                issue.closed
            ],
        )?;
    }
    Ok(issues.len())
}

fn apply_v1_comments(tx: &rusqlite::Transaction<'_>, comments: &[V1CommentRow]) -> Result<usize> {
    for comment in comments {
        let repo = map_v1_fleet(&comment.fleet);
        tx.execute(
            "INSERT INTO issue_comments (id, repo, number, author, body, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
               repo = excluded.repo,
               number = excluded.number,
               author = excluded.author,
               body = excluded.body,
               created_at = excluded.created_at",
            params![
                comment.id,
                repo,
                comment.number,
                comment.author,
                comment.body,
                comment.at
            ],
        )?;
    }
    Ok(comments.len())
}

fn row_to_v1_pr(r: &rusqlite::Row<'_>) -> rusqlite::Result<V1PrRow> {
    Ok(V1PrRow {
        fleet: r.get(0)?,
        number: r.get(1)?,
        issue: r.get(2)?,
        branch: r.get(3)?,
        base: r.get(4)?,
        title: r.get(5)?,
        body: r.get(6)?,
        head_sha: r.get(7)?,
        state: r.get(8)?,
        labels: r.get(9)?,
        merge_sha: r.get(10)?,
        created: r.get(11)?,
        updated: r.get(12)?,
        merged: r.get(13)?,
    })
}

fn existing_pr_guard(tx: &rusqlite::Transaction<'_>, repo: &str, pr: &V1PrRow, state_lower: &str) -> Result<()> {
    let existing: Option<(String, i64, Option<String>)> = tx
        .query_row(
            "SELECT state, draft, merge_sha FROM prs WHERE repo = ?1 AND number = ?2",
            params![repo, pr.number],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((existing_state, existing_draft, existing_merge_sha)) = existing else {
        return Ok(());
    };
    if state_lower == "merged" && existing_draft != 0 {
        anyhow::bail!(
            "cannot import merged PR {repo} #{}: existing PR is marked draft",
            pr.number
        );
    }
    if existing_state.eq_ignore_ascii_case("merged") {
        if state_lower != "merged" {
            anyhow::bail!(
                "cannot overwrite merged PR {repo} #{} with state={state_lower}",
                pr.number
            );
        }
        if existing_merge_sha != pr.merge_sha {
            anyhow::bail!(
                "cannot overwrite merged PR {repo} #{} with a different merge_sha",
                pr.number
            );
        }
    }
    Ok(())
}

fn upsert_v1_pr(tx: &rusqlite::Transaction<'_>, pr: &V1PrRow) -> Result<()> {
    let repo = map_v1_fleet(&pr.fleet);
    let state_lower = pr.state.to_lowercase();
    existing_pr_guard(tx, repo, pr, &state_lower)?;
    tx.execute(
        "INSERT INTO prs (repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(repo, number) DO UPDATE SET
           issue = excluded.issue,
           head_branch = excluded.head_branch,
           base_branch = excluded.base_branch,
           title = excluded.title,
           body = excluded.body,
           head_sha = excluded.head_sha,
           state = excluded.state,
           labels = excluded.labels,
           merge_sha = excluded.merge_sha,
           created_at = excluded.created_at,
           updated_at = excluded.updated_at,
           merged_at = excluded.merged_at",
        params![
            repo,
            pr.number,
            pr.issue,
            pr.branch,
            pr.base,
            pr.title,
            pr.body,
            pr.head_sha,
            state_lower,
            pr.labels,
            pr.merge_sha,
            pr.created,
            pr.updated,
            pr.merged
        ],
    )?;
    Ok(())
}

fn apply_v1_prs(tx: &rusqlite::Transaction<'_>, prs: &[V1PrRow]) -> Result<usize> {
    for pr in prs {
        upsert_v1_pr(tx, pr)?;
    }
    Ok(prs.len())
}

fn is_sqlite_lock_contention(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(sqlite_err, _)
            if matches!(
                sqlite_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn retry_jitter(attempt: u32) -> Duration {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    std::thread::current().id().hash(&mut hasher);
    attempt.hash(&mut hasher);
    Duration::from_millis(hasher.finish() % 5)
}

fn lock_deadline(budget: Duration) -> Instant {
    Instant::now() + budget
}

/// Run a SQLite startup step, retrying transient lock-contention errors (`SQLITE_BUSY` / `SQLITE_LOCKED`) with
/// bounded backoff until `deadline`.
///
/// SQLite bypasses `busy_timeout` on some lock-upgrade deadlocks (notably concurrent `PRAGMA journal_mode = WAL`
/// transitions on a rollback-journal database) and snapshot conflicts, returning `SQLITE_BUSY` immediately. Bounded
/// retrying absorbs that transient contention while surfacing genuine errors immediately and lock timeouts once
/// `deadline` elapses.
fn retry_while_busy<T>(
    conn: &mut Connection,
    deadline: Instant,
    mut op: impl FnMut(&mut Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let mut backoff = INITIAL_RETRY_BACKOFF;
    let mut attempt = 0_u32;
    loop {
        let remaining_before = deadline.saturating_duration_since(Instant::now());
        conn.busy_timeout(remaining_before)?;
        match op(conn) {
            Ok(val) => return Ok(val),
            Err(err) if is_sqlite_lock_contention(&err) => {
                if !conn.is_autocommit() {
                    drop(conn.execute_batch("ROLLBACK;"));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(err);
                }
                let delay = (backoff + retry_jitter(attempt)).min(remaining);
                std::thread::sleep(delay);
                backoff = backoff.saturating_mul(2).min(MAX_RETRY_BACKOFF);
                attempt = attempt.saturating_add(1);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Additive migration: older databases get the nullable inline-comment anchor columns; existing rows stay general
/// comments (all three `NULL`).
fn migrate_comment_anchors(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    migrate_columns(
        tx,
        "issue_comments",
        &[("file_path", "TEXT"), ("line", "INTEGER"), ("side", "TEXT")],
    )
}

/// Additive migration: older databases get `draft` on `prs` defaulting to ready (`0`).
fn migrate_prs(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    migrate_columns(tx, "prs", &[("draft", "INTEGER NOT NULL DEFAULT 0")])
}

/// Additive migration: older databases get `reject_co_authored_by` on `repo_protection` defaulting to off (`0`).
fn migrate_repo_protection(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    migrate_columns(
        tx,
        "repo_protection",
        &[("reject_co_authored_by", "INTEGER NOT NULL DEFAULT 0")],
    )
}

/// Add any missing `columns` to `table` inside the caller's `BEGIN IMMEDIATE` transaction so concurrent openers
/// serialize and never race on duplicate-column errors.
fn migrate_columns(tx: &rusqlite::Transaction<'_>, table: &str, columns: &[(&str, &str)]) -> rusqlite::Result<()> {
    let cols = {
        let mut stmt = tx.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?;
        let cols = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        cols
    };
    for (col, ty) in columns {
        if !cols.iter().any(|c| c == col) {
            tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {ty}"))?;
        }
    }
    Ok(())
}

/// A fresh bearer token `{prefix}<64 hex>`: 32 bytes from the OS CSPRNG (`/dev/urandom`), so it cannot be guessed
/// or brute-forced from its stored (or hook-embedded) sha256.
pub(crate) fn mint_token(prefix: &str) -> Result<String> {
    use std::io::Read;
    let mut bytes = [0_u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("reading /dev/urandom for a new token")?;
    Ok(format!("{prefix}{}", hex_encode(&bytes)))
}

/// Lowercase hex sha256 of `text`, as stored for agent keys and owner tokens.
pub(crate) fn sha256_hex(text: &str) -> String {
    hex_encode(&Sha256::digest(text.as_bytes()))
}

fn map_v1_fleet(fleet: &str) -> &str {
    match fleet {
        "drover" => "drover-archive",
        other => other,
    }
}

fn row_to_issue(r: &rusqlite::Row<'_>) -> rusqlite::Result<Issue> {
    let labels_raw: String = r.get(5)?;
    let labels: Vec<String> = serde_json::from_str(&labels_raw).unwrap_or_default();
    Ok(Issue {
        repo: r.get(0)?,
        number: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
        title: r.get(2)?,
        body: r.get(3)?,
        state: r.get(4)?,
        labels,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        closed_at: r.get(8)?,
    })
}

fn row_to_pr(r: &rusqlite::Row<'_>) -> rusqlite::Result<PullRequest> {
    let labels_raw: String = r.get(9)?;
    let labels: Vec<String> = serde_json::from_str(&labels_raw).unwrap_or_default();
    let issue_opt: Option<i64> = r.get(2)?;
    Ok(PullRequest {
        repo: r.get(0)?,
        number: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
        issue: issue_opt.and_then(|v| u64::try_from(v).ok()),
        head_branch: r.get(3)?,
        base_branch: r.get(4)?,
        title: r.get(5)?,
        body: r.get(6)?,
        head_sha: r.get(7)?,
        state: r.get(8)?,
        draft: r.get::<_, i64>(14)? != 0,
        labels,
        merge_sha: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        merged_at: r.get(13)?,
    })
}

fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<ForgeEvent> {
    let data_raw: String = r.get(5)?;
    let data: Value = serde_json::from_str(&data_raw).unwrap_or(Value::Null);
    Ok(ForgeEvent {
        seq: r.get(0)?,
        ts: r.get(1)?,
        repo: r.get(2)?,
        kind: r.get(3)?,
        actor: r.get(4)?,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_prs_without_draft() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE prs (
               repo TEXT NOT NULL,
               number INTEGER NOT NULL,
               issue INTEGER,
               head_branch TEXT NOT NULL,
               base_branch TEXT NOT NULL,
               title TEXT NOT NULL,
               body TEXT NOT NULL,
               head_sha TEXT NOT NULL,
               state TEXT NOT NULL,
               labels TEXT NOT NULL DEFAULT '[]',
               merge_sha TEXT,
               created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL,
               merged_at INTEGER,
               PRIMARY KEY (repo, number)
             );
             INSERT INTO prs (repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at)
             VALUES ('legacy', 1, NULL, 'feat/1', 'staging', 'Old PR', '', 'abc123', 'open', '[]', NULL, 1000, 1000, NULL);",
        )?;
        let mut store = AnvilStore::init(conn)?;
        // Running the migration again is idempotent.
        let tx = store
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        migrate_prs(&tx)?;
        tx.commit()?;
        let pr = store.get_pr("legacy", 1)?;
        assert!(!pr.draft);
        let drafted = store.update_pr("legacy", 1, None, None, Some(true))?;
        assert!(drafted.draft);
        let ready = store.update_pr("legacy", 1, None, None, Some(false))?;
        assert!(!ready.draft);
        Ok(())
    }

    #[test]
    fn migrates_legacy_repo_protection_without_reject_co_authored_by() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE repo_protection (
               repo TEXT PRIMARY KEY,
               protected_branches TEXT NOT NULL,
               require_checks TEXT NOT NULL DEFAULT '[]',
               owner_token_hash TEXT,
               updated_at INTEGER NOT NULL
             );
             INSERT INTO repo_protection (repo, protected_branches, require_checks, owner_token_hash, updated_at)
             VALUES ('legacy', '[\"main\"]', '[\"gatekeeper\"]', NULL, 1234);",
        )?;
        let store = AnvilStore::init(conn)?;
        let (prot, _) = store
            .get_protection("legacy")?
            .ok_or_else(|| anyhow!("expected legacy row"))?;
        assert!(!prot.reject_co_authored_by);
        assert_eq!(prot.protected_branches, ["main"]);
        assert_eq!(prot.require_checks, ["gatekeeper"]);
        store.put_protection("legacy", &["main".into()], &["gatekeeper".into()], None, true)?;
        let (updated, _) = store
            .get_protection("legacy")?
            .ok_or_else(|| anyhow!("expected updated legacy row"))?;
        assert!(updated.reject_co_authored_by);
        Ok(())
    }

    #[test]
    fn mark_pr_merged_refuses_draft_non_open_and_missing_prs() -> Result<()> {
        let store = AnvilStore::open_memory()?;
        let pr = store.create_pr("demo", None, "feat/1", "staging", "Draft PR", "", "abc123", true)?;

        let draft_err = store
            .mark_pr_merged("demo", pr.number, "deadbeef")
            .err()
            .ok_or_else(|| anyhow!("expected draft PR merge to fail"))?;
        assert!(draft_err.is::<crate::service::DraftMergeError>(), "{draft_err:#}");
        let still_draft = store.get_pr("demo", pr.number)?;
        assert_eq!(still_draft.state, "open");
        assert!(still_draft.draft);
        assert_eq!(still_draft.merge_sha, None);
        assert_eq!(still_draft.merged_at, None);

        store.update_pr("demo", pr.number, None, None, Some(false))?;
        store.update_pr("demo", pr.number, None, None, Some(true))?;
        let re_draft_err = store
            .mark_pr_merged("demo", pr.number, "deadbeef")
            .err()
            .ok_or_else(|| anyhow!("expected re-drafted PR merge to fail"))?;
        assert!(re_draft_err.is::<crate::service::DraftMergeError>(), "{re_draft_err:#}");

        store.update_pr("demo", pr.number, None, None, Some(false))?;
        let merged = store.mark_pr_merged("demo", pr.number, "deadbeef")?;
        assert_eq!(merged.state, "merged");
        assert!(!merged.draft);
        assert_eq!(merged.merge_sha.as_deref(), Some("deadbeef"));
        assert!(merged.merged_at.is_some());

        let again_err = store
            .mark_pr_merged("demo", pr.number, "cafebabe")
            .err()
            .ok_or_else(|| anyhow!("expected already-merged PR mark_pr_merged to fail"))?;
        assert!(again_err.to_string().contains("is not open"), "{again_err:#}");
        assert_eq!(store.get_pr("demo", pr.number)?.merge_sha.as_deref(), Some("deadbeef"));

        let edit_err = store
            .update_pr("demo", pr.number, None, None, Some(true))
            .err()
            .ok_or_else(|| anyhow!("expected editing merged PR to fail"))?;
        assert!(edit_err.to_string().contains("merged"), "{edit_err:#}");
        assert!(!store.get_pr("demo", pr.number)?.draft);

        let missing_err = store
            .mark_pr_merged("demo", 999, "cafebabe")
            .err()
            .ok_or_else(|| anyhow!("expected missing PR mark_pr_merged to fail"))?;
        assert!(missing_err.to_string().contains("not found"), "{missing_err:#}");
        Ok(())
    }

    #[test]
    fn memory_db_id_matches_shared_db_and_separates_independent_dbs() -> Result<()> {
        let pid = std::process::id();
        let shared_a1 = AnvilStore::open(Path::new(&format!("file:anvil_id_a_{pid}?mode=memory&cache=shared")))?;
        let shared_a2 = AnvilStore::open(Path::new(&format!("file:anvil_id_a_{pid}?cache=shared&mode=memory")))?;
        let shared_b = AnvilStore::open(Path::new(&format!("file:anvil_id_b_{pid}?mode=memory&cache=shared")))?;
        let priv_a = AnvilStore::open(Path::new(":memory:"))?;
        let priv_b = AnvilStore::open(Path::new(":memory:"))?;
        let priv_named_a = AnvilStore::open(Path::new(&format!("file:anvil_priv_{pid}?mode=memory")))?;
        let priv_named_b = AnvilStore::open(Path::new(&format!("file:anvil_priv_{pid}?mode=memory")))?;

        let id_a1 = shared_a1.memory_db_id()?;
        let id_a2 = shared_a2.memory_db_id()?;
        let id_b = shared_b.memory_db_id()?;
        let id_priv_a = priv_a.memory_db_id()?;
        let id_priv_b = priv_b.memory_db_id()?;
        let id_named_a = priv_named_a.memory_db_id()?;
        let id_named_b = priv_named_b.memory_db_id()?;

        assert_eq!(id_a1, id_a2, "same shared in-memory DB must share lock identity");
        let distinct = [id_a1, id_b, id_priv_a, id_priv_b, id_named_a, id_named_b];
        let unique: std::collections::HashSet<u64> = distinct.into_iter().collect();
        assert_eq!(
            unique.len(),
            distinct.len(),
            "independent in-memory DBs must receive distinct lock identities: {distinct:?}"
        );
        Ok(())
    }

    struct TempV1Db(PathBuf);

    impl Drop for TempV1Db {
        fn drop(&mut self) {
            drop(std::fs::remove_file(&self.0));
        }
    }

    fn make_v1_db(tag: &str, seed_sql: &str) -> Result<TempV1Db> {
        let path = std::env::temp_dir().join(format!("anvil-v1-import-{tag}-{}.db", std::process::id()));
        drop(std::fs::remove_file(&path));
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE issues(fleet, number, title, body, state, labels, created, updated, closed);
             CREATE TABLE issue_comments(id, fleet, number, author, body, at);
             CREATE TABLE prs(fleet, number, issue, branch, base, title, body, head_sha, state, labels, merge_sha, created, updated, merged);",
        )?;
        conn.execute_batch(seed_sql)?;
        Ok(TempV1Db(path))
    }

    impl AnvilStore {
        fn import_from_drover_v1(&mut self, v1_db: &Path) -> Result<ImportSummary> {
            let data = V1ImportData::load(v1_db)?;
            let locks = data.lockable_pr_keys();
            match self.apply_drover_v1_import(&data, &locks)? {
                V1ImportOutcome::Imported(summary) => Ok(summary),
                V1ImportOutcome::NeedPrLocks(_) => Err(anyhow!("unexpected missing PR locks in store import")),
            }
        }
    }

    #[test]
    fn import_drover_v1_preserves_existing_draft_and_comment_anchors() -> Result<()> {
        let v1 = make_v1_db(
            "preserve-draft",
            "INSERT INTO issues VALUES('demo', 1, 'Issue 1', '', 'OPEN', '[]', 1, 1, NULL);
             INSERT INTO issue_comments VALUES(1, 'demo', 1, 'alice', 'old body', 10);
             INSERT INTO prs VALUES('demo', 1, NULL, 'feature', 'staging', 'Initial title', '', 'abc', 'OPEN', '[]', NULL, 1, 1, NULL);",
        )?;
        let mut store = AnvilStore::open_memory()?;

        let first = store.import_from_drover_v1(&v1.0)?;
        assert_eq!((first.issues, first.comments, first.prs), (1, 1, 1));
        assert!(!store.get_pr("demo", 1)?.draft);

        store.update_pr("demo", 1, None, None, Some(true))?;
        store.conn.execute(
            "UPDATE issue_comments SET file_path = 'src/lib.rs', line = 42, side = 'new' WHERE id = 1",
            [],
        )?;

        Connection::open(&v1.0)?.execute_batch(
            "UPDATE prs SET title = 'Updated title' WHERE fleet = 'demo' AND number = 1;
             UPDATE issue_comments SET body = 'updated body' WHERE id = 1;",
        )?;
        store.import_from_drover_v1(&v1.0)?;

        let pr = store.get_pr("demo", 1)?;
        assert!(pr.draft, "repeating v1 import must not clear draft protection");
        assert_eq!(pr.title, "Updated title");
        let merge_err = store
            .mark_pr_merged("demo", 1, "deadbeef")
            .err()
            .ok_or_else(|| anyhow!("expected draft PR merge to fail after re-import"))?;
        assert!(merge_err.is::<crate::service::DraftMergeError>(), "{merge_err:#}");

        let comments = store.list_comments("demo", 1)?;
        let comment = comments
            .first()
            .ok_or_else(|| anyhow!("expected re-imported comment"))?;
        assert_eq!(comment.body, "updated body");
        assert_eq!(comment.file_path.as_deref(), Some("src/lib.rs"));
        assert_eq!(comment.line, Some(42));
        assert_eq!(comment.side.as_deref(), Some("new"));
        Ok(())
    }

    #[test]
    fn import_drover_v1_rejects_merged_pr_over_existing_draft() -> Result<()> {
        let v1 = make_v1_db(
            "reject-merged-draft",
            "INSERT INTO prs VALUES('drover', 1, NULL, 'feature', 'staging', 'Draft PR', '', 'abc', 'open', '[]', NULL, 1, 1, NULL);",
        )?;
        let mut store = AnvilStore::open_memory()?;

        store.import_from_drover_v1(&v1.0)?;
        store.update_pr("drover-archive", 1, None, None, Some(true))?;

        Connection::open(&v1.0)?.execute_batch(
            "INSERT INTO issues VALUES('drover', 2, 'Rolled back issue', '', 'open', '[]', 2, 2, NULL);
             UPDATE prs SET state = 'MERGED', merge_sha = 'deadbeef', merged = 2 WHERE fleet = 'drover' AND number = 1;",
        )?;
        let err = store
            .import_from_drover_v1(&v1.0)
            .err()
            .ok_or_else(|| anyhow!("expected merged import over draft PR to fail"))?;
        assert!(err.to_string().contains("marked draft"), "{err:#}");

        let pr = store.get_pr("drover-archive", 1)?;
        assert_eq!(pr.state, "open");
        assert!(pr.draft);
        assert_eq!(pr.merge_sha, None);
        assert_eq!(store.list_issues("drover-archive", false)?.len(), 0);
        Ok(())
    }

    #[test]
    fn import_drover_v1_rejects_overwriting_merged_pr_and_allows_idempotent_reimport() -> Result<()> {
        let v1 = make_v1_db(
            "reject-overwrite-merged",
            "INSERT INTO prs VALUES('demo', 1, NULL, 'feature', 'staging', 'PR 1', '', 'abc', 'closed', '[]', NULL, 1, 1, NULL);",
        )?;
        let mut store = AnvilStore::open_memory()?;
        store.create_pr("demo", None, "feature", "staging", "PR 1", "", "abc", false)?;
        store.mark_pr_merged("demo", 1, "95561f8")?;

        let closed_err = store
            .import_from_drover_v1(&v1.0)
            .err()
            .ok_or_else(|| anyhow!("expected closed import over merged PR to fail"))?;
        assert!(closed_err.to_string().contains("merged PR"), "{closed_err:#}");

        Connection::open(&v1.0)?.execute_batch(
            "UPDATE prs SET state = 'merged', merge_sha = 'deadbeef', merged = 2 WHERE fleet = 'demo' AND number = 1;",
        )?;
        let diff_sha_err = store
            .import_from_drover_v1(&v1.0)
            .err()
            .ok_or_else(|| anyhow!("expected different merge_sha over merged PR to fail"))?;
        assert!(diff_sha_err.to_string().contains("merge_sha"), "{diff_sha_err:#}");

        let still_merged = store.get_pr("demo", 1)?;
        assert_eq!(still_merged.state, "merged");
        assert_eq!(still_merged.merge_sha.as_deref(), Some("95561f8"));

        Connection::open(&v1.0)?.execute_batch(
            "UPDATE prs SET title = 'PR 1 updated', merge_sha = '95561f8' WHERE fleet = 'demo' AND number = 1;",
        )?;
        store.import_from_drover_v1(&v1.0)?;
        let updated = store.get_pr("demo", 1)?;
        assert_eq!(updated.state, "merged");
        assert_eq!(updated.merge_sha.as_deref(), Some("95561f8"));
        assert_eq!(updated.title, "PR 1 updated");
        Ok(())
    }

    #[test]
    fn apply_drover_v1_import_requests_missing_open_pr_locks() -> Result<()> {
        let v1 = make_v1_db(
            "need-pr-locks",
            "INSERT INTO issues VALUES('drover', 1, 'Issue 1', '', 'open', '[]', 1, 1, NULL);
             INSERT INTO prs VALUES('drover', 1, NULL, 'feature', 'staging', 'Closed PR', '', 'abc', 'closed', '[]', NULL, 1, 1, NULL);",
        )?;
        let mut store = AnvilStore::open_memory()?;
        store.create_pr(
            "drover-archive",
            None,
            "feature",
            "staging",
            "Open PR",
            "",
            "abc",
            false,
        )?;

        let data = V1ImportData::load(&v1.0)?;
        let empty = BTreeSet::new();
        let outcome = store.apply_drover_v1_import(&data, &empty)?;
        let V1ImportOutcome::NeedPrLocks(missing) = outcome else {
            return Err(anyhow!("expected NeedPrLocks when open PR lock is missing"));
        };
        assert_eq!(missing, BTreeSet::from([("drover-archive".to_string(), 1)]));
        assert_eq!(store.get_pr("drover-archive", 1)?.state, "open");
        assert_eq!(store.list_issues("drover-archive", false)?.len(), 0);
        Ok(())
    }

    fn temp_db_dir(tag: &str) -> Result<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!("anvil-db-{tag}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn create_old_rollback_db(path: &Path) -> Result<()> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE issue_comments (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               repo TEXT NOT NULL,
               number INTEGER NOT NULL,
               author TEXT NOT NULL,
               body TEXT NOT NULL,
               created_at INTEGER NOT NULL
             );
             INSERT INTO issue_comments (repo, number, author, body, created_at)
             VALUES ('demo', 1, 'old', 'hi', 5);
             CREATE TABLE repo_protection (
               repo TEXT PRIMARY KEY,
               protected_branches TEXT NOT NULL,
               require_checks TEXT NOT NULL DEFAULT '[]',
               owner_token_hash TEXT,
               updated_at INTEGER NOT NULL
             );
             INSERT INTO repo_protection (repo, protected_branches, require_checks, owner_token_hash, updated_at)
             VALUES ('legacy', '[\"main\"]', '[\"gatekeeper\"]', NULL, 1234);",
        )?;
        Ok(())
    }

    #[test]
    fn concurrent_open_of_old_db_enables_wal_and_applies_schema_migration_once() -> Result<()> {
        let base = temp_db_dir("concurrent-wal-once")?;
        let single_db = base.join("single.db");
        let race_db = base.join("race.db");
        create_old_rollback_db(&single_db)?;
        create_old_rollback_db(&race_db)?;

        drop(AnvilStore::open(&single_db)?);
        let expected_schema_version: i64 =
            Connection::open(&single_db)?.query_row("PRAGMA schema_version", [], |r| r.get(0))?;

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (db, barrier) = (race_db.clone(), std::sync::Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    AnvilStore::open(&db).map(drop).map_err(|e| format!("{e:#}"))
                })
            })
            .collect();
        for handle in handles {
            let result = handle.join().map_err(|_| anyhow!("open thread panicked"))?;
            assert_eq!(result, Ok(()), "concurrent open should succeed");
        }

        let check = Connection::open(&race_db)?;
        let journal_mode: String = check.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let actual_schema_version: i64 = check.query_row("PRAGMA schema_version", [], |r| r.get(0))?;
        assert_eq!(
            actual_schema_version, expected_schema_version,
            "schema migration should be applied once across concurrent openers"
        );

        let store = AnvilStore::open(&race_db)?;
        let comments = store.list_comments("demo", 1)?;
        assert_eq!(comments.len(), 1);
        assert_eq!(comments.first().map(|c| c.body.as_str()), Some("hi"));
        let (prot, _) = store
            .get_protection("legacy")?
            .ok_or_else(|| anyhow!("expected legacy protection row"))?;
        assert!(!prot.reject_co_authored_by);

        drop(store);
        drop(check);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn retry_while_busy_recovers_from_transient_exclusive_lock() -> Result<()> {
        let base = temp_db_dir("transient-lock")?;
        let db = base.join("anvil.db");
        create_old_rollback_db(&db)?;

        let locker = Connection::open(&db)?;
        locker.execute_batch("BEGIN EXCLUSIVE;")?;

        let mut conn = Connection::open(&db)?;
        let mut attempts = 0_u32;
        retry_while_busy(&mut conn, lock_deadline(BUSY_TIMEOUT), |c| {
            attempts += 1;
            if attempts == 1 {
                // Force immediate SQLITE_BUSY on attempt 1, simulating a lock-upgrade deadlock where SQLite bypasses
                // `busy_timeout`.
                c.busy_timeout(Duration::ZERO)?;
            }
            let res = c.execute_batch("PRAGMA journal_mode = WAL;");
            if res.is_err() && attempts == 1 {
                locker.execute_batch("COMMIT;")?;
            }
            res
        })?;

        assert_eq!(attempts, 2, "expected one retry after lock release");
        let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        drop(conn);
        drop(locker);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn open_fails_after_bounded_wait_when_lock_stays_held() -> Result<()> {
        let base = temp_db_dir("held-lock")?;
        let db = base.join("anvil.db");
        create_old_rollback_db(&db)?;

        let locker = Connection::open(&db)?;
        locker.execute_batch("BEGIN EXCLUSIVE;")?;

        let conn = Connection::open(&db)?;
        let Err(err) = AnvilStore::init_with_timeout(conn, Duration::from_millis(20)) else {
            return Err(anyhow!("expected DatabaseBusy while exclusive lock is held"));
        };

        let sqlite_err = err
            .downcast_ref::<rusqlite::Error>()
            .ok_or_else(|| anyhow!("expected rusqlite::Error, got {err:#}"))?;
        assert!(
            is_sqlite_lock_contention(sqlite_err),
            "expected SQLite lock contention error, got {sqlite_err:?}"
        );

        locker.execute_batch("ROLLBACK;")?;
        drop(locker);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn open_surfaces_non_lock_errors_without_retrying() -> Result<()> {
        let base = temp_db_dir("corrupt-db")?;
        let db = base.join("corrupt.db");
        std::fs::write(&db, b"not a sqlite database")?;

        let conn = Connection::open(&db)?;
        let Err(err) = AnvilStore::init_with_timeout(conn, BUSY_TIMEOUT) else {
            return Err(anyhow!("expected corrupt database error"));
        };
        let sqlite_err = err
            .downcast_ref::<rusqlite::Error>()
            .ok_or_else(|| anyhow!("expected rusqlite::Error, got {err:#}"))?;
        assert!(
            matches!(
                sqlite_err,
                rusqlite::Error::SqliteFailure(e, _) if e.code == rusqlite::ErrorCode::NotADatabase
            ),
            "expected NotADatabase, got {sqlite_err:?}"
        );

        let mut direct_conn = Connection::open(&db)?;
        let mut attempts = 0_u32;
        let Err(direct_err) = retry_while_busy(&mut direct_conn, lock_deadline(BUSY_TIMEOUT), |c| {
            attempts += 1;
            c.execute_batch("PRAGMA journal_mode = WAL;")
        }) else {
            return Err(anyhow!("expected NotADatabase from retry_while_busy"));
        };
        assert_eq!(attempts, 1, "genuine non-lock errors must not be retried");
        assert!(!is_sqlite_lock_contention(&direct_err));

        drop(direct_conn);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }
}
