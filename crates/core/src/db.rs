use crate::import;
use crate::model::{
    AgentKeyInfo, BranchProtection, CheckRun, FailingPr, ForgeEvent, ImportComment, ImportIssue, ImportPr,
    ImportRequest, ImportSummary, Issue, IssueComment, LineAnchor, PrState, PullRequest, WebhookSub,
};
use crate::service::parse_issue_state;
use crate::stats::FAILED_CHECK_STATES;
use crate::webhook::hex_encode;
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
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

const ISSUE_SELECT: &str =
    "SELECT repo, number, title, body, state, labels, created_at, updated_at, closed_at FROM issues";
const PR_SELECT: &str = "SELECT repo, number, issue, head_branch, base_branch, title, body, head_sha, state, \
                         labels, merge_sha, created_at, updated_at, merged_at, draft FROM prs";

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
        Self::init(Connection::open_in_memory()?)
    }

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
            migrate_columns(
                &tx,
                "issue_comments",
                &[("file_path", "TEXT"), ("line", "INTEGER"), ("side", "TEXT")],
            )?;
            migrate_prs(&tx)?;
            migrate_columns(
                &tx,
                "repo_protection",
                &[("reject_co_authored_by", "INTEGER NOT NULL DEFAULT 0")],
            )?;
            tx.commit()
        })?;

        conn.busy_timeout(busy_timeout)?;
        Ok(Self { conn })
    }

    fn query_vec<T, P: rusqlite::Params>(
        &self,
        sql: &str,
        p: P,
        f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let mut stmt = self.conn.prepare_cached(sql)?;
        let rows = stmt.query_map(p, f)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn query_opt<T, P: rusqlite::Params>(
        &self,
        sql: &str,
        p: P,
        f: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>> {
        Ok(self.conn.prepare_cached(sql)?.query_row(p, f).optional()?)
    }

    fn execute_cached<P: rusqlite::Params>(&self, sql: &str, p: P) -> Result<usize> {
        Ok(self.conn.prepare_cached(sql)?.execute(p)?)
    }

    pub(crate) fn get_repo_stats(&self, repo: &str, sha: &str, version: u32) -> Result<Option<(String, i64)>> {
        self.query_opt(
            "SELECT data, computed_at FROM repo_stats WHERE repo = ?1 AND sha = ?2 AND version = ?3",
            params![repo, sha, version],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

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
    pub(crate) fn now_ts() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }

    pub(crate) fn log_event(&self, repo: &str, kind: &str, actor: &str, data: &Value) -> Result<i64> {
        let raw = serde_json::to_string(data)?;
        self.conn.execute(
            "INSERT INTO events (ts, repo, kind, actor, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![Self::now_ts(), repo, kind, actor, raw],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn recent_events(&self, repo: Option<&str>, limit: usize) -> Result<Vec<ForgeEvent>> {
        let lim = i64::try_from(limit.min(500)).unwrap_or(100);
        self.query_vec(
            "SELECT seq, ts, repo, kind, actor, data FROM events WHERE (?1 IS NULL OR repo = ?1) ORDER BY seq DESC LIMIT ?2",
            params![repo, lim],
            row_to_event,
        )
    }

    pub(crate) fn with_write_tx<T>(&self, op: impl FnOnce() -> Result<T>) -> Result<T> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let out = op()?;
        tx.commit()?;
        Ok(out)
    }

    fn next_number(&self, repo: &str) -> Result<u64> {
        let max_n: i64 = self.conn.query_row(
            "SELECT MAX(n) FROM (
               SELECT COALESCE(MAX(number), 0) AS n FROM issues WHERE repo = ?1
               UNION ALL
               SELECT COALESCE(MAX(number), 0) AS n FROM prs WHERE repo = ?1
             )",
            params![repo],
            |r| r.get(0),
        )?;
        let next = max_n
            .checked_add(1)
            .ok_or_else(|| anyhow!("{repo} has no issue or PR number left after {max_n}"))?;
        Ok(u64::try_from(next)?)
    }

    pub(crate) fn all_repo_counts(&self) -> Result<HashMap<String, (u64, u64)>> {
        let rows = self.query_vec(
            "SELECT repo, SUM(open_issues), SUM(open_prs)
             FROM (
                 SELECT repo, COUNT(*) AS open_issues, 0 AS open_prs
                 FROM issues WHERE LOWER(state) = 'open' GROUP BY repo
                 UNION ALL
                 SELECT repo, 0 AS open_issues, COUNT(*) AS open_prs
                 FROM prs WHERE LOWER(state) = 'open' GROUP BY repo
             )
             GROUP BY repo",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                        u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                    ),
                ))
            },
        )?;
        Ok(rows.into_iter().collect())
    }

    pub fn list_issues(&self, repo: &str, open_only: bool) -> Result<Vec<Issue>> {
        let sql = format!("{ISSUE_SELECT} WHERE repo = ?1 AND (?2 = 0 OR LOWER(state) = 'open') ORDER BY number DESC");
        self.query_vec(&sql, params![repo, i64::from(open_only)], row_to_issue)
    }

    pub fn get_issue(&self, repo: &str, number: u64) -> Result<Issue> {
        let sql = format!("{ISSUE_SELECT} WHERE repo = ?1 AND number = ?2");
        self.query_opt(&sql, params![repo, i64::try_from(number)?], row_to_issue)?
            .ok_or_else(|| anyhow!("issue {repo} #{number} not found"))
    }

    pub fn create_issue(&self, repo: &str, title: &str, body: &str, labels: &[String]) -> Result<Issue> {
        self.with_write_tx(|| {
            let number = self.next_number(repo)?;
            let now = Self::now_ts();
            self.conn.execute(
                "INSERT INTO issues (repo, number, title, body, state, labels, created_at, updated_at, closed_at)
                 VALUES (?1, ?2, ?3, ?4, 'open', ?5, ?6, ?6, NULL)",
                params![
                    repo,
                    i64::try_from(number)?,
                    title,
                    body,
                    serde_json::to_string(labels)?,
                    now
                ],
            )?;
            self.get_issue(repo, number)
        })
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
        self.with_write_tx(|| {
            let cur = self.get_issue(repo, number)?;
            let now = Self::now_ts();
            let new_state = state.map(str::to_lowercase).unwrap_or(cur.state);
            let new_labels = serde_json::to_string(labels.unwrap_or(&cur.labels))?;
            let closed_at = (new_state == "closed").then(|| cur.closed_at.unwrap_or(now));
            self.conn.execute(
                "UPDATE issues SET title = ?1, body = ?2, state = ?3, labels = ?4, updated_at = ?5, closed_at = ?6
                 WHERE repo = ?7 AND number = ?8",
                params![
                    title.unwrap_or(&cur.title),
                    body.unwrap_or(&cur.body),
                    new_state,
                    new_labels,
                    now,
                    closed_at,
                    repo,
                    i64::try_from(number)?
                ],
            )?;
            self.get_issue(repo, number)
        })
    }

    pub fn list_comments(&self, repo: &str, number: u64) -> Result<Vec<IssueComment>> {
        self.query_vec(
            "SELECT id, repo, number, author, body, created_at, file_path, line, side
             FROM issue_comments WHERE repo = ?1 AND number = ?2 ORDER BY id ASC",
            params![repo, i64::try_from(number)?],
            |r| {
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
            },
        )
    }

    /// Add a general comment, or with `anchor` an inline comment on one diff line (`anchor` is validated by the caller).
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
        Ok(IssueComment {
            id: self.conn.last_insert_rowid(),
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
        let sql = format!("{PR_SELECT} WHERE repo = ?1 AND (?2 = 0 OR LOWER(state) = 'open') ORDER BY number DESC");
        self.query_vec(&sql, params![repo, i64::from(open_only)], row_to_pr)
    }

    /// Whether PR `number` exists in `repo`; `Err` only for database failures.
    pub fn pr_exists(&self, repo: &str, number: u64) -> Result<bool> {
        Ok(self
            .query_opt(
                "SELECT 1 FROM prs WHERE repo = ?1 AND number = ?2",
                params![repo, i64::try_from(number)?],
                |_| Ok(()),
            )?
            .is_some())
    }

    pub fn get_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let sql = format!("{PR_SELECT} WHERE repo = ?1 AND number = ?2");
        self.query_opt(&sql, params![repo, i64::try_from(number)?], row_to_pr)?
            .ok_or_else(|| anyhow!("PR {repo} #{number} not found"))
    }

    /// Validate the whole request, then import it in one transaction: either every item is stored or none is.
    pub fn import_history(&self, repo: &str, req: &ImportRequest) -> Result<ImportSummary> {
        import::validate(req)?;
        self.with_write_tx(|| {
            let mut summary = ImportSummary::default();
            for item in &req.issues {
                self.import_one_issue(repo, item, req.skip_existing, &mut summary)?;
            }
            for item in &req.prs {
                self.import_one_pr(repo, item, req.skip_existing, &mut summary)?;
            }
            Ok(summary)
        })
    }

    fn already_imported(&self, repo: &str, kind: &str, num: i64, skip_existing: bool) -> Result<bool> {
        let taken_by: Option<String> = self.query_opt(
            "SELECT kind FROM (
               SELECT 'issue' AS kind FROM issues WHERE repo = ?1 AND number = ?2
               UNION ALL
               SELECT 'PR' AS kind FROM prs WHERE repo = ?1 AND number = ?2
             ) ORDER BY kind = ?3 DESC LIMIT 1",
            params![repo, num, kind],
            |r| r.get(0),
        )?;
        let Some(taken_by) = taken_by else {
            return Ok(false);
        };
        let article = if taken_by == "issue" { "an" } else { "a" };
        anyhow::ensure!(
            skip_existing && taken_by == kind,
            "cannot import {kind} {repo} #{num}: {article} {taken_by} already has that number"
        );
        Ok(true)
    }

    fn insert_imported_comments(&self, repo: &str, num: i64, comments: &[ImportComment]) -> Result<usize> {
        let mut oldest_first: Vec<_> = comments.iter().collect();
        oldest_first.sort_by_key(|c| c.created_at);
        for c in oldest_first {
            self.execute_cached(
                "INSERT INTO issue_comments (repo, number, author, body, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![repo, num, &c.author, &c.body, c.created_at],
            )?;
        }
        Ok(comments.len())
    }

    fn import_one_issue(
        &self,
        repo: &str,
        item: &ImportIssue,
        skip_existing: bool,
        summary: &mut ImportSummary,
    ) -> Result<()> {
        let num = i64::try_from(item.number)?;
        if self.already_imported(repo, "issue", num, skip_existing)? {
            summary.issues_skipped += 1;
            return Ok(());
        }
        let state = parse_issue_state(&item.state)?;
        let labels_json = serde_json::to_string(&item.labels)?;
        self.execute_cached(
            "INSERT INTO issues (repo, number, title, body, state, labels, created_at, updated_at, closed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                repo,
                num,
                &item.title,
                &item.body,
                state,
                labels_json,
                item.created_at,
                item.updated_at,
                item.closed_at
            ],
        )?;
        summary.issues_imported += 1;
        summary.comments_imported += self.insert_imported_comments(repo, num, &item.comments)?;
        Ok(())
    }

    fn import_one_pr(
        &self,
        repo: &str,
        item: &ImportPr,
        skip_existing: bool,
        summary: &mut ImportSummary,
    ) -> Result<()> {
        let num = i64::try_from(item.number)?;
        if self.already_imported(repo, "PR", num, skip_existing)? {
            summary.prs_skipped += 1;
            return Ok(());
        }
        let state = import::parse_pr_state(&item.state)?;
        let (head, base) = (&item.head_branch, &item.base_branch);
        if state == "open" && !self.open_prs_between(repo, head, base)?.is_empty() {
            return Err(self.duplicate_pr_error(repo, head, base)?);
        }
        let labels_json = serde_json::to_string(&item.labels)?;
        self.execute_cached(
            "INSERT INTO prs (repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at, draft)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                repo,
                num,
                item.issue.map(i64::try_from).transpose()?,
                head,
                base,
                &item.title,
                &item.body,
                &item.head_sha,
                state,
                labels_json,
                &item.merge_sha,
                item.created_at,
                item.updated_at,
                item.merged_at,
                i64::from(item.draft)
            ],
        )?;
        summary.prs_imported += 1;
        summary.comments_imported += self.insert_imported_comments(repo, num, &item.comments)?;
        Ok(())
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
        self.with_write_tx(|| {
            let number = self.next_number(repo)?;
            let now = Self::now_ts();
            let inserted = self.conn.execute(
                "INSERT INTO prs (repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at, draft)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', '[]', NULL, ?9, ?9, NULL, ?10
                 WHERE NOT EXISTS (
                   SELECT 1 FROM prs WHERE repo = ?1 AND head_branch = ?4 AND base_branch = ?5 AND LOWER(state) = 'open')",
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
            if inserted == 0 {
                return Err(self.duplicate_pr_error(repo, head_branch, base_branch)?);
            }
            self.get_pr(repo, number)
        })
    }

    pub(crate) fn open_prs_between(
        &self,
        repo: &str,
        head_branch: &str,
        base_branch: &str,
    ) -> Result<Vec<PullRequest>> {
        let sql = format!(
            "{PR_SELECT} WHERE repo = ?1 AND head_branch = ?2 AND base_branch = ?3 AND LOWER(state) = 'open' ORDER BY number"
        );
        self.query_vec(&sql, params![repo, head_branch, base_branch], row_to_pr)
    }

    fn duplicate_pr_error(&self, repo: &str, head_branch: &str, base_branch: &str) -> Result<anyhow::Error> {
        let open = self.open_prs_between(repo, head_branch, base_branch)?;
        Ok(open.into_iter().next().map_or_else(
            || anyhow!("another PR from `{head_branch}` into `{base_branch}` in {repo} just closed; try again"),
            |pr| anyhow::Error::new(crate::service::DuplicatePrError::new(pr)),
        ))
    }

    #[allow(clippy::too_many_arguments, reason = "PR update takes each editable column directly")]
    pub(crate) fn update_pr(
        &self,
        repo: &str,
        number: u64,
        title: Option<&str>,
        body: Option<&str>,
        draft: Option<bool>,
        state: Option<PrState>,
    ) -> Result<PullRequest> {
        let draft_int = draft.map(i64::from);
        let changed = self.conn.execute(
            "UPDATE prs SET title = COALESCE(?1, title), body = COALESCE(?2, body), draft = COALESCE(?3, draft), updated_at = ?4,
               state = COALESCE(?7, state)
             WHERE repo = ?5 AND number = ?6 AND (LOWER(state) = 'open' OR (?7 = 'open' AND LOWER(state) = 'closed'
               AND NOT EXISTS (
                 SELECT 1 FROM prs AS other WHERE other.repo = prs.repo AND other.head_branch = prs.head_branch
                   AND other.base_branch = prs.base_branch AND LOWER(other.state) = 'open')))",
            params![
                title,
                body,
                draft_int,
                Self::now_ts(),
                repo,
                i64::try_from(number)?,
                state.map(PrState::as_str)
            ],
        )?;
        if changed == 0 {
            let cur = self.get_pr(repo, number)?;
            if state == Some(PrState::Open) && cur.state.eq_ignore_ascii_case("closed") {
                return Err(self.duplicate_pr_error(repo, &cur.head_branch, &cur.base_branch)?);
            }
            return Err(anyhow!(
                "PR {repo} #{number} is {}; only open PRs can be edited",
                cur.state
            ));
        }
        self.get_pr(repo, number)
    }

    pub(crate) fn close_open_pr(&self, repo: &str, number: u64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE prs SET state = 'closed', updated_at = ?1 WHERE repo = ?2 AND number = ?3 AND LOWER(state) = 'open'",
            params![Self::now_ts(), repo, i64::try_from(number)?],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn update_pr_head_sha(&self, repo: &str, number: u64, old_sha: &str, new_sha: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE prs SET head_sha = ?1, updated_at = ?2
             WHERE repo = ?3 AND number = ?4 AND head_sha = ?5 AND LOWER(state) = 'open'",
            params![new_sha, Self::now_ts(), repo, i64::try_from(number)?, old_sha],
        )?;
        Ok(changed > 0)
    }

    pub(crate) fn mark_pr_merged(
        &self,
        repo: &str,
        number: u64,
        head_sha: &str,
        merge_sha: &str,
    ) -> Result<PullRequest> {
        let now = Self::now_ts();
        let changed = self.conn.execute(
            "UPDATE prs SET state = 'merged', head_sha = ?5, merge_sha = ?1, merged_at = ?2, updated_at = ?2
             WHERE repo = ?3 AND number = ?4 AND LOWER(state) = 'open' AND draft = 0",
            params![merge_sha, now, repo, i64::try_from(number)?, head_sha],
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
        self.query_vec(
            "SELECT repo, sha, name, state, summary, updated_at FROM checks WHERE repo = ?1 AND sha = ?2 ORDER BY name ASC",
            params![repo, sha],
            |r| {
                Ok(CheckRun {
                    repo: r.get(0)?,
                    sha: r.get(1)?,
                    name: r.get(2)?,
                    state: r.get(3)?,
                    summary: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            },
        )
    }

    pub(crate) fn open_ready_prs(&self) -> Result<Vec<PullRequest>> {
        let sql = format!("{PR_SELECT} WHERE LOWER(state) = 'open' AND draft = 0 ORDER BY repo, number");
        self.query_vec(&sql, [], row_to_pr)
    }

    pub(crate) fn failing_prs(&self) -> Result<Vec<FailingPr>> {
        let failed = FAILED_CHECK_STATES.map(|_| "?").join(", ");
        let sql = format!(
            "SELECT p.repo, p.number, p.title, p.head_branch, p.base_branch, p.head_sha, p.updated_at, COUNT(*)
             FROM prs AS p JOIN checks AS c ON c.repo = p.repo AND c.sha = p.head_sha
             WHERE LOWER(p.state) = 'open' AND p.draft = 0 AND c.state IN ({failed})
             GROUP BY p.repo, p.number
             ORDER BY p.updated_at DESC, p.repo, p.number"
        );
        self.query_vec(&sql, FAILED_CHECK_STATES, |r| {
            Ok(FailingPr {
                repo: r.get(0)?,
                number: r.get(1)?,
                title: r.get(2)?,
                head_branch: r.get(3)?,
                base_branch: r.get(4)?,
                head_sha: r.get(5)?,
                updated_at: r.get(6)?,
                failed_checks: r.get(7)?,
            })
        })
    }

    pub fn set_check(&self, repo: &str, sha: &str, name: &str, state: &str, summary: &str) -> Result<CheckRun> {
        let now = Self::now_ts();
        let state = state.to_lowercase();
        self.conn.execute(
            "INSERT INTO checks (repo, sha, name, state, summary, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(repo, sha, name) DO UPDATE SET state = excluded.state, summary = excluded.summary, updated_at = excluded.updated_at",
            params![repo, sha, name, state, summary, now],
        )?;
        Ok(CheckRun {
            repo: repo.to_string(),
            sha: sha.to_string(),
            name: name.to_string(),
            state,
            summary: summary.to_string(),
            updated_at: now,
        })
    }

    pub fn add_webhook(&self, url: &str, repo: Option<&str>, events: &[String], secret: &str) -> Result<WebhookSub> {
        self.conn.execute(
            "INSERT INTO webhooks (url, repo, events, secret, active) VALUES (?1, ?2, ?3, ?4, 1)",
            params![url, repo, serde_json::to_string(events)?, secret],
        )?;
        Ok(WebhookSub {
            id: self.conn.last_insert_rowid(),
            url: url.to_string(),
            repo: repo.map(ToString::to_string),
            events: events.to_vec(),
            active: true,
        })
    }

    pub fn list_webhooks(&self) -> Result<Vec<WebhookSub>> {
        self.query_vec(
            "SELECT id, url, repo, events, active FROM webhooks ORDER BY id ASC",
            [],
            |r| {
                let ev_raw: String = r.get(3)?;
                Ok(WebhookSub {
                    id: r.get(0)?,
                    url: r.get(1)?,
                    repo: r.get(2)?,
                    events: serde_json::from_str(&ev_raw).unwrap_or_default(),
                    active: r.get::<_, i64>(4)? != 0,
                })
            },
        )
    }

    pub(crate) fn matching_webhooks(&self, repo: &str, event: &str) -> Result<Vec<(String, String)>> {
        let rows = self.query_vec(
            "SELECT url, secret, repo, events FROM webhooks WHERE active = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )?;
        Ok(rows
            .into_iter()
            .filter(|(_, _, sub_repo, ev_raw)| {
                sub_repo.as_deref().is_none_or(|sr| sr == repo) && {
                    let events: Vec<String> = serde_json::from_str(ev_raw).unwrap_or_default();
                    events.is_empty() || events.iter().any(|e| e == "*" || e == event)
                }
            })
            .map(|(url, secret, _, _)| (url, secret))
            .collect())
    }

    pub fn remove_webhook(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM webhooks WHERE id = ?1", params![id])? > 0)
    }

    pub fn create_agent_key(&self, name: &str) -> Result<String> {
        let raw_token = mint_token("anv_")?;
        self.conn.execute(
            "INSERT INTO agent_keys (name, token_hash, created_at, revoked_at) VALUES (?1, ?2, ?3, NULL)
             ON CONFLICT(name) DO UPDATE SET token_hash = excluded.token_hash, created_at = excluded.created_at, revoked_at = NULL",
            params![name, sha256_hex(&raw_token), Self::now_ts()],
        )?;
        Ok(raw_token)
    }

    pub fn verify_agent_key(&self, token: &str) -> Result<Option<String>> {
        self.query_opt(
            "SELECT name FROM agent_keys WHERE token_hash = ?1 AND revoked_at IS NULL",
            params![sha256_hex(token)],
            |r| r.get(0),
        )
    }

    pub fn list_agent_keys(&self) -> Result<Vec<AgentKeyInfo>> {
        self.query_vec(
            "SELECT name, created_at, revoked_at FROM agent_keys ORDER BY name ASC",
            [],
            |r| {
                Ok(AgentKeyInfo {
                    name: r.get(0)?,
                    created_at: r.get(1)?,
                    revoked_at: r.get(2)?,
                })
            },
        )
    }

    pub fn revoke_agent_key(&self, name: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE agent_keys SET revoked_at = ?1 WHERE name = ?2 AND revoked_at IS NULL",
            params![Self::now_ts(), name],
        )?;
        Ok(n > 0)
    }

    pub(crate) fn get_protection(&self, repo: &str) -> Result<Option<(BranchProtection, Option<String>)>> {
        let Some((branches, checks, owner_token_hash, reject, updated_at)) = self.query_opt(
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
        )?
        else {
            return Ok(None);
        };
        let protection = BranchProtection {
            repo: repo.to_string(),
            protected_branches: serde_json::from_str(&branches).context("corrupt protected_branches")?,
            require_checks: serde_json::from_str(&checks).context("corrupt require_checks")?,
            owner_token_set: owner_token_hash.is_some(),
            reject_co_authored_by: reject != 0,
            updated_at: Some(updated_at),
        };
        Ok(Some((protection, owner_token_hash)))
    }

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

fn migrate_prs(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    migrate_columns(tx, "prs", &[("draft", "INTEGER NOT NULL DEFAULT 0")])
}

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

pub(crate) fn mint_token(prefix: &str) -> Result<String> {
    use std::io::Read;
    let mut bytes = [0_u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("reading /dev/urandom for a new token")?;
    Ok(format!("{prefix}{}", hex_encode(&bytes)))
}

pub(crate) fn sha256_hex(text: &str) -> String {
    hex_encode(&Sha256::digest(text.as_bytes()))
}

fn row_to_issue(r: &rusqlite::Row<'_>) -> rusqlite::Result<Issue> {
    let labels_raw: String = r.get(5)?;
    Ok(Issue {
        repo: r.get(0)?,
        number: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
        title: r.get(2)?,
        body: r.get(3)?,
        state: r.get(4)?,
        labels: serde_json::from_str(&labels_raw).unwrap_or_default(),
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
        closed_at: r.get(8)?,
    })
}

fn row_to_pr(r: &rusqlite::Row<'_>) -> rusqlite::Result<PullRequest> {
    let labels_raw: String = r.get(9)?;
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
        labels: serde_json::from_str(&labels_raw).unwrap_or_default(),
        merge_sha: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        merged_at: r.get(13)?,
    })
}

fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<ForgeEvent> {
    let data_raw: String = r.get(5)?;
    Ok(ForgeEvent {
        seq: r.get(0)?,
        ts: r.get(1)?,
        repo: r.get(2)?,
        kind: r.get(3)?,
        actor: r.get(4)?,
        data: serde_json::from_str(&data_raw).unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbering_stops_with_an_error_when_no_number_is_left() -> Result<()> {
        let store = AnvilStore::open_memory()?;
        store.create_issue("demo", "First", "", &[])?;
        store.conn.execute("UPDATE issues SET number = ?1", [i64::MAX])?;
        let err = failed(store.create_issue("demo", "Next", "", &[]))?;
        assert!(err.to_string().contains("no issue or PR number left"), "{err}");
        assert_eq!(store.list_issues("demo", false)?.len(), 1);
        Ok(())
    }

    const LEGACY_PROTECTION: &str = "CREATE TABLE repo_protection (
          repo TEXT PRIMARY KEY,
          protected_branches TEXT NOT NULL,
          require_checks TEXT NOT NULL DEFAULT '[]',
          owner_token_hash TEXT,
          updated_at INTEGER NOT NULL
    );
    INSERT INTO repo_protection (repo, protected_branches, require_checks, owner_token_hash, updated_at)
    VALUES ('legacy', '[\"main\"]', '[\"gatekeeper\"]', NULL, 1234);";

    fn failed<T>(result: Result<T>) -> Result<anyhow::Error> {
        result.err().ok_or_else(|| anyhow!("expected an error"))
    }

    fn race<T: Send + 'static>(
        db: &Path,
        writers: usize,
        job: impl Fn(usize, &AnvilStore) -> Result<T> + Copy + Send + 'static,
    ) -> Result<Vec<T>> {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(writers));
        let handles = (0..writers)
            .map(|writer| {
                let (store, barrier) = (AnvilStore::open(db)?, std::sync::Arc::clone(&barrier));
                Ok(std::thread::spawn(move || {
                    barrier.wait();
                    job(writer, &store)
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        let join = |h: std::thread::JoinHandle<Result<T>>| h.join().map_err(|_| anyhow!("writer thread panicked"))?;
        handles.into_iter().map(join).collect()
    }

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
        let tx = store
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        migrate_prs(&tx)?;
        tx.commit()?;
        let pr = store.get_pr("legacy", 1)?;
        assert!(!pr.draft);
        let drafted = store.update_pr("legacy", 1, None, None, Some(true), None)?;
        assert!(drafted.draft);
        let ready = store.update_pr("legacy", 1, None, None, Some(false), None)?;
        assert!(!ready.draft);
        Ok(())
    }

    #[test]
    fn migrates_legacy_repo_protection_without_reject_co_authored_by() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(LEGACY_PROTECTION)?;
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

        let draft_err = failed(store.mark_pr_merged("demo", pr.number, "abc123", "deadbeef"))?;
        assert!(draft_err.is::<crate::service::DraftMergeError>(), "{draft_err:#}");
        let still_draft = store.get_pr("demo", pr.number)?;
        assert_eq!(still_draft.state, "open");
        assert!(still_draft.draft);
        assert_eq!(still_draft.merge_sha, None);
        assert_eq!(still_draft.merged_at, None);

        store.update_pr("demo", pr.number, None, None, Some(false), None)?;
        store.update_pr("demo", pr.number, None, None, Some(true), None)?;
        let re_draft_err = failed(store.mark_pr_merged("demo", pr.number, "abc123", "deadbeef"))?;
        assert!(re_draft_err.is::<crate::service::DraftMergeError>(), "{re_draft_err:#}");

        store.update_pr("demo", pr.number, None, None, Some(false), None)?;
        assert!(store.update_pr_head_sha("demo", pr.number, "abc123", "later-tip")?);
        let merged = store.mark_pr_merged("demo", pr.number, "abc123", "deadbeef")?;
        assert_eq!(merged.head_sha, "abc123");
        assert_eq!(merged.state, "merged");
        assert!(!merged.draft);
        assert_eq!(merged.merge_sha.as_deref(), Some("deadbeef"));
        assert!(merged.merged_at.is_some());

        let again_err = failed(store.mark_pr_merged("demo", pr.number, "abc123", "cafebabe"))?;
        assert!(again_err.to_string().contains("is not open"), "{again_err:#}");
        assert_eq!(store.get_pr("demo", pr.number)?.merge_sha.as_deref(), Some("deadbeef"));

        let edit_err = failed(store.update_pr("demo", pr.number, None, None, Some(true), None))?;
        assert!(edit_err.to_string().contains("merged"), "{edit_err:#}");
        assert!(!store.get_pr("demo", pr.number)?.draft);

        let missing_err = failed(store.mark_pr_merged("demo", 999, "abc123", "cafebabe"))?;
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
             VALUES ('demo', 1, 'old', 'hi', 5);",
        )?;
        Ok(conn.execute_batch(LEGACY_PROTECTION)?)
    }

    #[test]
    fn bug_71_concurrent_open_of_old_db_enables_wal_and_applies_schema_migration_once() -> Result<()> {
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
    fn bug_71_retry_while_busy_recovers_from_transient_exclusive_lock() -> Result<()> {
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

    #[test]
    fn bug_65_concurrent_stores_allocate_disjoint_issue_and_pr_numbers() -> Result<()> {
        const PER_WRITER: usize = 25;
        let base = temp_db_dir("number-race")?;
        let db = base.join("anvil.db");
        let taken = race(&db, 4, |writer, store| {
            (0..PER_WRITER)
                .map(|i| {
                    let name = format!("w{writer}-{i}");
                    if writer % 2 == 0 {
                        return Ok(store.create_issue("demo", &name, "", &[])?.number);
                    }
                    let pr = store.create_pr("demo", None, &name, "staging", &name, "", "abc123", false)?;
                    Ok(pr.number)
                })
                .collect::<Result<Vec<u64>>>()
        })?;
        let mut numbers = taken.concat();
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=100).collect::<Vec<u64>>());

        let store = AnvilStore::open(&db)?;
        assert_eq!(store.list_issues("demo", false)?.len(), 2 * PER_WRITER);
        assert_eq!(store.list_prs("demo", false)?.len(), 2 * PER_WRITER);
        drop(store);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn bug_65_concurrent_update_issue_keeps_edits_to_distinct_fields() -> Result<()> {
        let base = temp_db_dir("update-race")?;
        let db = base.join("anvil.db");
        let number = AnvilStore::open(&db)?.create_issue("demo", "0", "0", &[])?.number;
        race(&db, 2, move |writer, store| {
            let edits_title = writer == 0;
            for i in 1..=100 {
                let text = i.to_string();
                let (title, body) = if edits_title {
                    (Some(text.as_str()), None)
                } else {
                    (None, Some(text.as_str()))
                };
                let before = store.get_issue("demo", number)?;
                let own = if edits_title { before.title } else { before.body };
                anyhow::ensure!(own == (i - 1).to_string(), "edit {} was overwritten by {own}", i - 1);
                store.update_issue("demo", number, title, body, None, None)?;
            }
            Ok(())
        })?;
        let last = AnvilStore::open(&db)?.get_issue("demo", number)?;
        assert_eq!((last.title.as_str(), last.body.as_str()), ("100", "100"));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }
}
