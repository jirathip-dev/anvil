use super::fixture::{init_work_repo, Fixture};
use super::support::{commit, git, temp_base};
use anvil_core::model::{ForgeEvent, PullRequest};
use anvil_core::{AnvilService, DuplicatePrError};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

impl Fixture {
    pub fn new(tag: &str) -> Result<Self> {
        let base = temp_base(tag);
        let (forge, work) = (base.join("forge"), base.join("work"));
        let svc = AnvilService::open(forge.clone(), &base.join("anvil.db"))?;
        let svc = svc.with_pr_lock_timeout(Duration::from_millis(50));
        init_work_repo(&svc, &forge, &work)?;
        push_file(&work, "a.txt", "staging")?;
        for branch in ["feat/2", "feat/1"] {
            git(&work, &["checkout", "-q", "-b", branch, "staging"])?;
            push_file(&work, "b.txt", branch)?;
        }
        Ok(Self { base, forge, work, svc })
    }

    fn set_state(&self, number: u64, state: &str) -> Result<PullRequest> {
        self.svc
            .update_pr("demo", number, None, None, None, Some(state), "test")
    }

    fn state(&self, number: u64) -> Result<String> {
        Ok(self.svc.get_pr("demo", number)?.state)
    }

    fn insert_legacy_duplicate(&self, of: u64, number: u64) -> Result<()> {
        rusqlite::Connection::open(self.base.join("anvil.db"))?.execute(
            "INSERT INTO prs (repo, number, head_branch, base_branch, title, body, head_sha, state, created_at, updated_at)
             SELECT repo, ?1, head_branch, base_branch, title, body, head_sha, state, created_at, updated_at
             FROM prs WHERE number = ?2",
            [i64::try_from(number)?, i64::try_from(of)?],
        )?;
        Ok(())
    }

    fn events(&self, prefix: &str) -> Result<Vec<ForgeEvent>> {
        let events = self.svc.recent_events(Some("demo"), 100)?;
        Ok(events
            .into_iter()
            .rev()
            .filter(|e| e.kind.starts_with(prefix))
            .collect())
    }

    fn event_kinds(&self) -> Result<Vec<String>> {
        Ok(self.events("pr.")?.into_iter().map(|e| e.kind).collect())
    }
}

fn push_file(work: &Path, file: &str, branch: &str) -> Result<()> {
    commit(work, file, branch)?;
    git(work, &["push", "-q", "origin", branch])?;
    Ok(())
}

fn error<T>(result: Result<T>) -> Result<anyhow::Error> {
    result.err().context("expected a refusal")
}

#[test]
fn close_and_reopen_move_an_unmerged_pr() -> Result<()> {
    let fx = Fixture::new("pr-close")?;
    let n = fx.open_pr("feat/1", "staging", "Title")?.number;

    let closed = fx.set_state(n, "CLOSED")?;
    assert_eq!(
        (closed.state.as_str(), closed.merge_sha, closed.merged_at),
        ("closed", None, None)
    );
    assert_eq!(fx.set_state(n, "closed")?.state, "closed");
    assert_eq!(fx.svc.list_prs("demo", true)?, Vec::new());
    let refused = fx.merge_err("demo", n, false)?;
    assert!(refused.to_string().contains("is not open"), "{refused:#}");

    for state in [None, Some("closed")] {
        let late = error(fx.svc.update_pr("demo", n, Some("Late"), None, None, state, "test"))?;
        assert!(late.to_string().contains("only open PRs can be edited"), "{late:#}");
    }
    let unknown = error(fx.set_state(n, "merged"))?;
    assert!(unknown.to_string().contains("`state` must be"), "{unknown:#}");

    let reopened = fx
        .svc
        .update_pr("demo", n, Some("Again"), None, None, Some("open"), "test")?;
    assert_eq!((reopened.state.as_str(), reopened.title.as_str()), ("open", "Again"));
    assert_eq!(
        fx.event_kinds()?,
        ["pr.opened", "pr.closed", "pr.reopened", "pr.edited"]
    );
    assert_eq!(fx.svc.merge_pr("demo", n, false, "test")?.state, "merged");
    Ok(())
}

#[test]
fn reopening_reads_the_head_pushed_while_closed() -> Result<()> {
    let fx = Fixture::new("pr-reopen-head")?;
    let pr = fx.open_pr("feat/1", "staging", "Title")?;
    fx.set_state(pr.number, "closed")?;
    push_file(&fx.work, "c.txt", "feat/1")?;

    assert_eq!(fx.svc.get_pr("demo", pr.number)?.head_sha, pr.head_sha);
    let reopened = fx.set_state(pr.number, "open")?;
    assert_eq!(reopened.head_sha, git(&fx.work, &["rev-parse", "HEAD"])?);
    Ok(())
}

#[test]
fn a_merged_pr_is_never_closed_or_reopened() -> Result<()> {
    let fx = Fixture::new("pr-merged-state")?;
    let n = fx.open_pr("feat/1", "staging", "Title")?.number;
    let merged = fx.svc.merge_pr("demo", n, false, "test")?;

    for state in ["open", "closed"] {
        let err = error(fx.set_state(n, state))?;
        assert!(
            err.to_string().contains("is merged; it cannot be closed or reopened"),
            "{err:#}"
        );
    }
    assert_eq!(fx.svc.get_pr("demo", n)?, merged);
    assert_eq!(fx.event_kinds()?, ["pr.opened", "pr.merged"]);
    Ok(())
}

#[test]
fn a_second_open_pr_for_the_same_branches_is_refused() -> Result<()> {
    let fx = Fixture::new("pr-duplicate")?;
    let first = fx.open_pr("feat/1", "staging", "Title")?.number;

    let err = error(fx.open_pr("feat/1", "staging", "Title"))?;
    assert!(err.is::<DuplicatePrError>(), "{err:#}");
    assert_eq!(
        err.to_string(),
        "PR demo #1 is already open from `feat/1` into `staging`"
    );
    fx.open_pr("feat/1", "main", "Title")?;
    fx.open_pr("feat/2", "staging", "Title")?;

    fx.set_state(first, "closed")?;
    let second = fx.open_pr("feat/1", "staging", "Title")?.number;
    assert!(error(fx.set_state(first, "open"))?.is::<DuplicatePrError>());
    assert_eq!(fx.state(first)?, "closed");
    fx.set_state(second, "closed")?;
    assert_eq!(fx.set_state(first, "open")?.state, "open");
    Ok(())
}

#[test]
fn bug_89_a_merge_closes_only_the_duplicates_of_its_branches() -> Result<()> {
    let fx = Fixture::new("pr-merge-duplicates")?;
    let merged = fx.open_pr("feat/1", "staging", "Title")?.number;
    let other_base = fx.open_pr("feat/1", "main", "Title")?.number;
    let other_head = fx.open_pr("feat/2", "staging", "Title")?.number;
    fx.insert_legacy_duplicate(merged, 50)?;
    fx.insert_legacy_duplicate(merged, 51)?;

    fx.svc.merge_pr("demo", merged, false, "test")?;
    assert_eq!(fx.state(merged)?, "merged");
    for duplicate in [50, 51] {
        assert_eq!(fx.state(duplicate)?, "closed");
        assert_eq!(fx.svc.get_pr("demo", duplicate)?.merge_sha, None);
    }
    for unrelated in [other_base, other_head] {
        assert_eq!(fx.state(unrelated)?, "open");
    }
    let closed: Vec<Value> = fx.events("pr.closed")?.into_iter().map(|e| e.data).collect();
    let data = |n: u64| json!({ "number": n, "head": "feat/1", "base": "staging", "duplicate_of": merged });
    assert_eq!(closed, [data(50), data(51)]);
    Ok(())
}

#[test]
fn a_busy_duplicate_is_reported_without_failing_the_merge() -> Result<()> {
    let fx = Fixture::new("pr-busy-duplicate")?;
    let merged = fx.open_pr("feat/1", "staging", "Title")?.number;
    fx.insert_legacy_duplicate(merged, 50)?;
    let lock_dir = fx.base.join("anvil.db.pr-locks/demo");
    std::fs::create_dir_all(&lock_dir)?;
    let held = std::fs::File::create(lock_dir.join("50.lock"))?;
    held.lock()?;

    assert_eq!(fx.svc.merge_pr("demo", merged, false, "test")?.state, "merged");
    assert_eq!(fx.state(50)?, "open");
    let failed = fx.events("pr.close_failed")?;
    let data = &failed.first().context("missing pr.close_failed")?.data;
    assert_eq!(
        (data.get("number"), data.get("duplicate_of")),
        (Some(&json!(50)), Some(&json!(merged)))
    );

    drop(held);
    assert_eq!(fx.set_state(50, "closed")?.state, "closed");
    Ok(())
}
