use crate::model::{
    AgentKeyInfo, BranchProtection, CheckRun, ForgeEvent, ImportSummary, Issue, IssueComment, LineAnchor, PullRequest,
    WebhookSub,
};
use crate::webhook::hex_encode;
use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct AnvilStore {
    conn: Connection,
}

impl AnvilStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening anvil db {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;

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
             );",
        )?;
        migrate_comment_anchors(&conn)?;
        migrate_repo_protection(&conn)?;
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
            "SELECT repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at
             FROM prs WHERE repo = ?1 AND LOWER(state) = 'open' ORDER BY number DESC"
        } else {
            "SELECT repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at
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
                "SELECT repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at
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
    ) -> Result<PullRequest> {
        let number = self.next_number(repo)?;
        let now = Self::now_ts();
        self.conn.execute(
            "INSERT INTO prs (repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', '[]', NULL, ?9, ?9, NULL)",
            params![
                repo,
                i64::try_from(number)?,
                issue.map(i64::try_from).transpose()?,
                head_branch,
                base_branch,
                title,
                body,
                head_sha,
                now
            ],
        )?;
        self.get_pr(repo, number)
    }

    /// Replace an open PR's `title` and/or `body`, leaving a `None` field as it was.
    ///
    /// The state check and the write are one conditional `UPDATE`, so a PR merged or closed
    /// concurrently can't be edited. Errors if the PR does not exist or is not open.
    pub fn update_pr(&self, repo: &str, number: u64, title: Option<&str>, body: Option<&str>) -> Result<PullRequest> {
        let changed = self.conn.execute(
            "UPDATE prs SET title = COALESCE(?1, title), body = COALESCE(?2, body), updated_at = ?3
             WHERE repo = ?4 AND number = ?5 AND LOWER(state) = 'open'",
            params![title, body, Self::now_ts(), repo, i64::try_from(number)?],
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

    pub fn mark_pr_merged(&self, repo: &str, number: u64, merge_sha: &str) -> Result<PullRequest> {
        let now = Self::now_ts();
        self.conn.execute(
            "UPDATE prs SET state = 'merged', merge_sha = ?1, merged_at = ?2, updated_at = ?2
             WHERE repo = ?3 AND number = ?4",
            params![merge_sha, now, repo, i64::try_from(number)?],
        )?;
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

    /// Clean one-shot import of issues, comments, and PRs from a Drover v1 SQLite `state.db`.
    /// Maps old `drover` fleet -> `drover-archive` and normalizes states to lowercase.
    pub fn import_from_drover_v1(&mut self, v1_db: &Path) -> Result<ImportSummary> {
        let src = Connection::open(v1_db).with_context(|| format!("opening v1 state db {}", v1_db.display()))?;
        let tx = self.conn.transaction()?;
        let mut issues_n = 0usize;
        let mut comments_n = 0usize;
        let mut prs_n = 0usize;

        {
            let mut stmt =
                src.prepare("SELECT fleet, number, title, body, state, labels, created, updated, closed FROM issues")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                ))
            })?;
            for row in rows {
                let (fleet, num, title, body, state, labels, created, updated, closed) = row?;
                let repo = map_v1_fleet(&fleet);
                tx.execute(
                    "INSERT OR REPLACE INTO issues (repo, number, title, body, state, labels, created_at, updated_at, closed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        repo,
                        num,
                        title,
                        body,
                        state.to_lowercase(),
                        labels,
                        created,
                        updated,
                        closed
                    ],
                )?;
                issues_n += 1;
            }
        }

        {
            let mut stmt = src.prepare("SELECT id, fleet, number, author, body, at FROM issue_comments")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?;
            for row in rows {
                let (id, fleet, num, author, body, at) = row?;
                let repo = map_v1_fleet(&fleet);
                tx.execute(
                    "INSERT OR REPLACE INTO issue_comments (id, repo, number, author, body, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![id, repo, num, author, body, at],
                )?;
                comments_n += 1;
            }
        }

        {
            let mut stmt = src.prepare(
                "SELECT fleet, number, issue, branch, base, title, body, head_sha, state, labels, merge_sha, created, updated, merged FROM prs",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, i64>(12)?,
                    r.get::<_, Option<i64>>(13)?,
                ))
            })?;
            for row in rows {
                let (
                    fleet,
                    num,
                    issue,
                    branch,
                    base,
                    title,
                    body,
                    head_sha,
                    state,
                    labels,
                    merge_sha,
                    created,
                    updated,
                    merged,
                ) = row?;
                let repo = map_v1_fleet(&fleet);
                tx.execute(
                    "INSERT OR REPLACE INTO prs (repo, number, issue, head_branch, base_branch, title, body, head_sha, state, labels, merge_sha, created_at, updated_at, merged_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        repo,
                        num,
                        issue,
                        branch,
                        base,
                        title,
                        body,
                        head_sha,
                        state.to_lowercase(),
                        labels,
                        merge_sha,
                        created,
                        updated,
                        merged
                    ],
                )?;
                prs_n += 1;
            }
        }

        tx.commit()?;
        Ok(ImportSummary {
            issues: issues_n,
            comments: comments_n,
            prs: prs_n,
        })
    }
}

/// Additive migration: older databases get the nullable inline-comment anchor columns; existing rows stay general
/// comments (all three `NULL`).
fn migrate_comment_anchors(conn: &Connection) -> Result<()> {
    migrate_columns(
        conn,
        "issue_comments",
        &[("file_path", "TEXT"), ("line", "INTEGER"), ("side", "TEXT")],
    )
}

/// Additive migration: older databases get `reject_co_authored_by` on `repo_protection` defaulting to off (`0`).
fn migrate_repo_protection(conn: &Connection) -> Result<()> {
    migrate_columns(
        conn,
        "repo_protection",
        &[("reject_co_authored_by", "INTEGER NOT NULL DEFAULT 0")],
    )
}

/// Add any missing `columns` to `table` in one `BEGIN IMMEDIATE` transaction so concurrent openers wait on
/// `busy_timeout` instead of racing on duplicate-column errors.
fn migrate_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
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
    tx.commit()?;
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
}
