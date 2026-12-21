//! Inline PR diff line comments: anchor validation, storage, and the additive migration of older databases.

use crate::db::AnvilStore;
use crate::model::LineAnchor;
use crate::AnvilService;
use anyhow::{ensure, Result};
use std::path::PathBuf;
use std::process::Command;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anvil-comments-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    dir
}

fn git(dir: &std::path::Path, args: &[&str]) -> Result<()> {
    let st = Command::new("git").current_dir(dir).args(args).status()?;
    ensure!(st.success(), "git {args:?} failed");
    Ok(())
}

#[test]
fn line_anchor_validates_fields() -> Result<()> {
    assert_eq!(AnvilService::line_anchor(None, None, None)?, None);
    assert_eq!(
        AnvilService::line_anchor(Some("/src/a.rs"), Some(3), None)?,
        Some(LineAnchor {
            file_path: "src/a.rs".into(),
            line: 3,
            side: "new".into()
        })
    );
    assert_eq!(
        AnvilService::line_anchor(Some("a.rs"), Some(1), Some("old"))?.map(|a| a.side),
        Some("old".into())
    );
    for (path, line, side) in [
        (None, Some(1), None),
        (Some("a.rs"), None, None),
        (None, None, Some("new")),
        (Some("a.rs"), Some(0), None),
        (Some("a.rs"), Some(1), Some("left")),
        (Some("../etc/passwd"), Some(1), None),
        (Some("/"), Some(1), None),
    ] {
        assert!(
            AnvilService::line_anchor(path, line, side).is_err(),
            "{path:?} {line:?} {side:?} must be rejected"
        );
    }
    Ok(())
}

/// A service with repo `demo` and an open PR `feat` → `main` whose diff turns `a.rs` from `a` into `a` + `b`.
fn demo_pr(tag: &str) -> Result<(PathBuf, AnvilService, u64)> {
    let base = temp_dir(tag);
    let (forge, work) = (base.join("forge"), base.join("work"));
    let svc = AnvilService::open_memory(forge.clone())?;
    svc.create_repo("demo", "main", "test")?;
    std::fs::create_dir_all(&work)?;
    let origin = forge.join("demo.git").to_string_lossy().into_owned();
    git(&work, &["init", "-q", "-b", "main"])?;
    git(&work, &["config", "user.name", "t"])?;
    git(&work, &["config", "user.email", "t@local"])?;
    std::fs::write(work.join("a.rs"), "a\n")?;
    git(&work, &["add", "."])?;
    git(&work, &["commit", "-q", "-m", "init"])?;
    git(&work, &["checkout", "-q", "-b", "feat"])?;
    std::fs::write(work.join("a.rs"), "a\nb\n")?;
    git(&work, &["commit", "-q", "-am", "b"])?;
    git(&work, &["push", "-q", &origin, "main", "feat"])?;
    let pr = svc.create_pr("demo", None, "feat", "main", "Add b", "", false, "test")?;

    Ok((base, svc, pr.number))
}

#[test]
fn pr_comments_store_anchors_next_to_general_comments() -> Result<()> {
    let (base, svc, number) = demo_pr("pr")?;
    let general = svc.add_pr_comment("demo", number, "alice", "looks good", None)?;
    assert_eq!(
        (general.file_path.as_deref(), general.line, general.side.as_deref()),
        (None, None, None)
    );
    let anchor = AnvilService::line_anchor(Some("a.rs"), Some(2), Some("new"))?;
    let inline = svc.add_pr_comment("demo", number, "bob", "nit: b?", anchor.as_ref())?;
    assert_eq!(inline.file_path.as_deref(), Some("a.rs"));

    let listed = svc.list_pr_comments("demo", number)?;
    assert_eq!(listed, vec![general.clone(), inline]);
    assert_eq!(
        svc.list_comments("demo", number)?.len(),
        2,
        "issue endpoint sees the same thread"
    );
    let json = serde_json::to_value(&general)?;
    assert!(
        json.get("file_path").is_none(),
        "general comments keep their old JSON shape: {json}"
    );

    assert!(svc.add_pr_comment("demo", 999, "x", "hi", None).is_err(), "unknown PR");
    assert!(svc.list_pr_comments("demo", 999).is_err(), "unknown PR");
    assert!(
        svc.add_pr_comment("demo", number, "x", "  ", None).is_err(),
        "empty body"
    );
    let kinds: Vec<String> = svc
        .recent_events(Some("demo"), 50)?
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.iter().any(|k| k == "pr.commented"), "{kinds:?}");
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn pr_comment_anchors_must_be_in_the_diff() -> Result<()> {
    let (base, svc, number) = demo_pr("anchor")?;
    // Anchors must point at a line the PR diff shows: `a.rs` is `a` (context) then `+b`.
    for (path, line, side) in [
        ("does/not/exist.rs", 1, "new"),
        ("a.rs", 99_999, "new"),
        ("a.rs", 2, "old"),
        ("a.rs", 3, "new"),
    ] {
        let anchor = AnvilService::line_anchor(Some(path), Some(line), Some(side))?;
        let err = svc.add_pr_comment("demo", number, "x", "orphan", anchor.as_ref());
        assert!(err.is_err(), "{path}:{line} {side} is not in the diff");
    }
    let context = AnvilService::line_anchor(Some("a.rs"), Some(1), Some("old"))?;
    assert!(svc
        .add_pr_comment("demo", number, "x", "context line", context.as_ref())
        .is_ok());
    assert_eq!(
        svc.list_pr_comments("demo", number)?.len(),
        1,
        "rejected anchors store nothing"
    );
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn pr_comment_anchors_survive_git_config_that_changes_diff_output() -> Result<()> {
    let (base, svc, number) = demo_pr("gitcfg")?;
    let bare_repo = base.join("forge").join("demo.git");
    // Each of these changes what a bare `git diff` prints: other path prefixes, ANSI colour, a stand-in diff tool.
    for (key, value) in [
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("color.ui", "always"),
        ("color.diff", "always"),
        ("diff.external", "echo"),
    ] {
        git(&bare_repo, &["config", key, value])?;
    }
    let diff = svc.pr_diff("demo", number)?;
    assert!(
        diff.contains("--- a/a.rs\n+++ b/a.rs\n") && !diff.contains('\u{1b}'),
        "diff must keep plain a/ b/ headers: {diff:?}"
    );
    for (line, side) in [(2, "new"), (1, "old")] {
        let anchor = AnvilService::line_anchor(Some("a.rs"), Some(line), Some(side))?;
        svc.add_pr_comment("demo", number, "x", "inline", anchor.as_ref())?;
    }
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn old_database_gains_anchor_columns_and_keeps_its_comments() -> Result<()> {
    let base = temp_dir("migrate");
    std::fs::create_dir_all(&base)?;
    let db = base.join("anvil.db");
    {
        let conn = rusqlite::Connection::open(&db)?;
        conn.execute_batch(
            "CREATE TABLE issue_comments (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               repo TEXT NOT NULL,
               number INTEGER NOT NULL,
               author TEXT NOT NULL,
               body TEXT NOT NULL,
               created_at INTEGER NOT NULL
             );
             INSERT INTO issue_comments (repo, number, author, body, created_at) VALUES ('demo', 1, 'old', 'hi', 5);",
        )?;
    }
    for _ in 0..2 {
        // Opening twice proves the migration is idempotent.
        let store = AnvilStore::open(&db)?;
        let old = store.list_comments("demo", 1)?;
        assert_eq!(old.len(), 1);
        assert_eq!(
            old.first().map(|c| (c.body.as_str(), c.file_path.clone())),
            Some(("hi", None))
        );
    }
    let store = AnvilStore::open(&db)?;
    let anchor = LineAnchor {
        file_path: "x.rs".into(),
        line: 7,
        side: "old".into(),
    };
    store.add_comment("demo", 1, "new", "inline", Some(&anchor))?;
    let all = store.list_comments("demo", 1)?;
    assert_eq!(all.get(1).and_then(|c| c.line), Some(7));
    assert_eq!(all.get(1).and_then(|c| c.side.clone()), Some("old".into()));
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn old_database_opened_by_many_processes_at_once_migrates_once() -> Result<()> {
    let base = temp_dir("migrate-race");
    std::fs::create_dir_all(&base)?;
    let db = base.join("anvil.db");
    {
        let conn = rusqlite::Connection::open(&db)?;
        conn.execute_batch(
            "CREATE TABLE issue_comments (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               repo TEXT NOT NULL,
               number INTEGER NOT NULL,
               author TEXT NOT NULL,
               body TEXT NOT NULL,
               created_at INTEGER NOT NULL
             );",
        )?;
    }
    // Like `anvil serve` and CLI commands starting together: each open checks then alters the old table.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (db, barrier) = (db.clone(), std::sync::Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                AnvilStore::open(&db).map(drop).map_err(|e| e.to_string())
            })
        })
        .collect();
    for h in handles {
        let joined = h.join().map_err(|_| anyhow::anyhow!("open thread panicked"))?;
        assert_eq!(joined, Ok(()), "a concurrent open failed");
    }
    let conn = rusqlite::Connection::open(&db)?;
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('issue_comments') WHERE name IN ('file_path', 'line', 'side')",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(n, 3);
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}
