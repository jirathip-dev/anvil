//! Cross-process regression test: `anvil pr merge` and `anvil pr edit --draft` running in separate OS
//! processes must serialize so a PR can never end up both `state = "merged"` and `draft = true`.

#![cfg(unix)]

use anyhow::{ensure, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn run_git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let out = cmd.args(args).output()?;
    ensure!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn anvil_cmd(cwd: Option<&Path>, root: &Path, db: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anvil"));
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.args(["--forge-dir", &root.to_string_lossy(), "--db", db])
        .args(args);
    cmd
}

fn seed_repo_and_pr(root: &Path, bare: &Path, db: &str) -> Result<()> {
    let work = root.join("w");
    run_git(None, &["init", "-q", "-b", "staging", &work.to_string_lossy()])?;
    run_git(Some(&work), &["config", "user.name", "Test"])?;
    run_git(Some(&work), &["config", "user.email", "test@local"])?;
    run_git(Some(&work), &["commit", "-qm", "root", "--allow-empty"])?;
    run_git(Some(&work), &["checkout", "-qb", "feat"])?;
    std::fs::write(work.join("file"), "feat\n")?;
    run_git(Some(&work), &["add", "file"])?;
    run_git(Some(&work), &["commit", "-qm", "change"])?;
    run_git(
        None,
        &[
            "clone",
            "-q",
            "--bare",
            &work.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    )?;

    let create = anvil_cmd(
        None,
        root,
        db,
        &[
            "pr", "create", "demo", "--head", "feat", "--base", "staging", "--title", "test",
        ],
    )
    .output()?;
    ensure!(
        create.status.success(),
        "pr create failed: {}",
        String::from_utf8_lossy(&create.stderr)
    );
    Ok(())
}

type PausedSignal = (mpsc::Receiver<std::io::Result<Vec<u8>>>, std::thread::JoinHandle<()>);

/// Install a `pre-receive` hook synchronized via POSIX FIFOs and return a channel that fires when paused.
fn install_fifo_hook(bare: &Path, paused_fifo: &Path, resume_fifo: &Path) -> Result<PausedSignal> {
    let mk = Command::new("mkfifo").args([paused_fifo, resume_fifo]).output()?;
    ensure!(
        mk.status.success(),
        "mkfifo failed: {}",
        String::from_utf8_lossy(&mk.stderr)
    );

    let hook = bare.join("hooks/pre-receive");
    let script = format!(
        "#!/bin/sh\nprintf 'paused\\n' > '{}'\ncat '{}' > /dev/null\n",
        paused_fifo.display(),
        resume_fifo.display(),
    );
    std::fs::write(&hook, script)?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;

    let (tx, rx) = mpsc::channel();
    let path = paused_fifo.to_path_buf();
    let reader = std::thread::spawn(move || drop(tx.send(std::fs::read(&path))));
    Ok((rx, reader))
}

#[derive(Clone, Copy)]
enum RaceVariant {
    SameForge,
    SeparateForge,
    RelativeUriAlias,
    AbsoluteUriAlias,
}

fn race_args(root: &Path, db_abs: &str, variant: RaceVariant) -> Result<(Option<PathBuf>, String, PathBuf, String)> {
    match variant {
        RaceVariant::SameForge => Ok((None, db_abs.to_string(), root.to_path_buf(), db_abs.to_string())),
        RaceVariant::SeparateForge => {
            let empty = root.join("empty");
            std::fs::create_dir_all(&empty)?;
            Ok((None, db_abs.to_string(), empty, db_abs.to_string()))
        }
        RaceVariant::RelativeUriAlias => Ok((
            Some(root.to_path_buf()),
            "db".to_string(),
            root.to_path_buf(),
            "file:db".to_string(),
        )),
        RaceVariant::AbsoluteUriAlias => Ok((
            Some(root.to_path_buf()),
            db_abs.to_string(),
            root.to_path_buf(),
            format!("file://{db_abs}?mode=rwc"),
        )),
    }
}

fn assert_single_lock_dir(root: &Path) -> Result<()> {
    let mut lock_dirs = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with("file:"),
            "SQLite URI must not create a literal directory or lock path: {name}"
        );
        if name.ends_with(".pr-locks") {
            lock_dirs.push(name);
        }
    }
    assert_eq!(lock_dirs, vec!["db.pr-locks"]);
    Ok(())
}

fn assert_race_outputs(
    root: &Path,
    db_abs: &str,
    merge_out: &std::process::Output,
    edit_out: &std::process::Output,
) -> Result<()> {
    ensure!(
        merge_out.status.success(),
        "pr merge failed: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    let merged: serde_json::Value = serde_json::from_slice(&merge_out.stdout)?;
    assert_eq!(merged.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(merged.get("draft"), Some(&serde_json::json!(false)));

    assert!(
        !edit_out.status.success(),
        "pr edit --draft must fail once the serialized merge completed: {}",
        String::from_utf8_lossy(&edit_out.stdout)
    );
    let edit_err = String::from_utf8_lossy(&edit_out.stderr);
    assert!(edit_err.contains("merged"), "unexpected edit stderr: {edit_err}");

    let list_out = anvil_cmd(None, root, db_abs, &["--json", "pr", "ls", "demo", "--all"]).output()?;
    ensure!(list_out.status.success(), "pr ls failed");
    let prs: serde_json::Value = serde_json::from_slice(&list_out.stdout)?;
    assert_eq!(prs.pointer("/0/state"), Some(&serde_json::json!("merged")));
    assert_eq!(prs.pointer("/0/draft"), Some(&serde_json::json!(false)));
    assert_single_lock_dir(root)
}

fn run_cross_process_draft_race(tag: &str, variant: RaceVariant) -> Result<()> {
    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-draft-race-{tag}-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let bare = root.0.join("demo.git");
    let db_abs = root.0.join("db").to_string_lossy().into_owned();
    seed_repo_and_pr(&root.0, &bare, &db_abs)?;
    let (cwd, merge_db, edit_forge, edit_db) = race_args(&root.0, &db_abs, variant)?;

    let (paused_fifo, resume_fifo) = (root.0.join("paused.fifo"), root.0.join("resume.fifo"));
    let (paused_rx, reader) = install_fifo_hook(&bare, &paused_fifo, &resume_fifo)?;

    let merge_child = anvil_cmd(cwd.as_deref(), &root.0, &merge_db, &["pr", "merge", "demo", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    paused_rx
        .recv_timeout(Duration::from_secs(30))
        .map_err(|_| anyhow::anyhow!("timed out waiting for pre-receive hook"))??;
    reader.join().map_err(|_| anyhow::anyhow!("fifo reader panicked"))?;

    let (edit_tx, edit_rx) = mpsc::channel();
    let edit_child = anvil_cmd(
        cwd.as_deref(),
        &edit_forge,
        &edit_db,
        &["pr", "edit", "demo", "1", "--draft"],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()?;
    let edit_thread = std::thread::spawn(move || drop(edit_tx.send(edit_child.wait_with_output())));

    // Verify `pr edit --draft` stays blocked on the PR lock while `pr merge` is paused in `pre-receive`.
    let edit_blocked = edit_rx.recv_timeout(Duration::from_millis(150)).is_err();
    std::fs::write(&resume_fifo, b"go")?;
    assert!(
        edit_blocked,
        "anvil pr edit --draft exited while anvil pr merge was paused in pre-receive"
    );

    let merge_out = merge_child.wait_with_output()?;
    let edit_out = edit_rx.recv_timeout(Duration::from_secs(30))??;
    edit_thread
        .join()
        .map_err(|_| anyhow::anyhow!("edit waiter panicked"))?;
    assert_race_outputs(&root.0, &db_abs, &merge_out, &edit_out)
}

#[test]
fn cross_process_pr_merge_and_draft_edit_serialize() -> Result<()> {
    run_cross_process_draft_race("same-forge", RaceVariant::SameForge)
}

#[test]
fn cross_process_pr_merge_and_draft_edit_serialize_across_forge_dirs() -> Result<()> {
    run_cross_process_draft_race("diff-forge", RaceVariant::SeparateForge)
}

#[test]
fn cross_process_pr_merge_and_draft_edit_serialize_across_relative_db_uri_alias() -> Result<()> {
    run_cross_process_draft_race("uri-rel-alias", RaceVariant::RelativeUriAlias)
}

#[test]
fn cross_process_pr_merge_and_draft_edit_serialize_across_absolute_db_uri_alias() -> Result<()> {
    run_cross_process_draft_race("uri-abs-alias", RaceVariant::AbsoluteUriAlias)
}

fn create_pr_cli(root: &Path, db: &str, head: &str, title: &str) -> Result<()> {
    let out = anvil_cmd(
        None,
        root,
        db,
        &[
            "pr", "create", "demo", "--head", head, "--base", "staging", "--title", title,
        ],
    )
    .output()?;
    ensure!(
        out.status.success(),
        "pr create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn write_hook(bare: &Path, script: &str) -> Result<()> {
    let hook = bare.join("hooks/pre-receive");
    std::fs::write(&hook, script)?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[test]
fn pre_receive_hook_edits_other_pr_during_merge_without_deadlock() -> Result<()> {
    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-hook-other-pr-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let bare = root.0.join("demo.git");
    let db = root.0.join("db").to_string_lossy().into_owned();
    seed_repo_and_pr(&root.0, &bare, &db)?;
    create_pr_cli(&root.0, &db, "staging", "second pr")?;

    let script = format!(
        "#!/bin/sh\nexec '{}' --forge-dir '{}' --db '{}' pr edit demo 2 --title updated >/dev/null\n",
        env!("CARGO_BIN_EXE_anvil"),
        root.0.display(),
        db,
    );
    write_hook(&bare, &script)?;

    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "demo", "1"]).output()?;
    ensure!(
        merge_out.status.success(),
        "merge failed when pre-receive edited PR #2: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );

    let list_out = anvil_cmd(None, &root.0, &db, &["--json", "pr", "ls", "demo", "--all"]).output()?;
    ensure!(list_out.status.success(), "pr ls failed");
    let prs: serde_json::Value = serde_json::from_slice(&list_out.stdout)?;
    let arr = prs
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("expected PR array from pr ls"))?;
    let pr1 = arr
        .iter()
        .find(|p| p.get("number") == Some(&serde_json::json!(1)))
        .ok_or_else(|| anyhow::anyhow!("missing PR #1"))?;
    let pr2 = arr
        .iter()
        .find(|p| p.get("number") == Some(&serde_json::json!(2)))
        .ok_or_else(|| anyhow::anyhow!("missing PR #2"))?;
    assert_eq!(pr1.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(pr2.get("state"), Some(&serde_json::json!("open")));
    assert_eq!(pr2.get("title"), Some(&serde_json::json!("updated")));
    assert_single_lock_dir(&root.0)
}

#[test]
fn pre_receive_hook_editing_same_pr_fails_fast_without_deadlock() -> Result<()> {
    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-hook-same-pr-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let bare = root.0.join("demo.git");
    let db = root.0.join("db").to_string_lossy().into_owned();
    let err_log = root.0.join("hook-edit-err.txt");
    seed_repo_and_pr(&root.0, &bare, &db)?;

    // Attempt a synchronous edit of PR #1 from PR #1's own pre-receive hook: must fail fast with
    // busy/re-entrant contention rather than deadlocking, then let the merge finish cleanly.
    let script = format!(
        "#!/bin/sh\n'{}' --forge-dir '{}' --db '{}' pr edit demo 1 --title reentrant >/dev/null 2>'{}'\n\
         if [ $? -eq 0 ]; then exit 1; fi\nexit 0\n",
        env!("CARGO_BIN_EXE_anvil"),
        root.0.display(),
        db,
        err_log.display(),
    );
    write_hook(&bare, &script)?;

    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "demo", "1"]).output()?;
    ensure!(
        merge_out.status.success(),
        "merge failed when pre-receive attempted same-PR edit: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    let hook_stderr = std::fs::read_to_string(&err_log)?;
    assert!(
        hook_stderr.contains("is busy"),
        "expected busy contention error in hook stderr, got: {hook_stderr}"
    );
    Ok(())
}

fn spawn_paused_merge(root: &Path, bare: &Path, db: &str) -> Result<(std::process::Child, PathBuf)> {
    let (paused_fifo, resume_fifo) = (root.join("paused.fifo"), root.join("resume.fifo"));
    let (paused_rx, reader) = install_fifo_hook(bare, &paused_fifo, &resume_fifo)?;

    let merge_child = anvil_cmd(None, root, db, &["pr", "merge", "demo", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    paused_rx
        .recv_timeout(Duration::from_secs(30))
        .map_err(|_| anyhow::anyhow!("timed out waiting for pre-receive hook"))??;
    reader.join().map_err(|_| anyhow::anyhow!("fifo reader panicked"))?;
    Ok((merge_child, resume_fifo))
}

#[test]
fn cross_process_pr_edit_respects_lock_timeout_env() -> Result<()> {
    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-lock-timeout-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let bare = root.0.join("demo.git");
    let db = root.0.join("db").to_string_lossy().into_owned();
    seed_repo_and_pr(&root.0, &bare, &db)?;
    let (merge_child, resume_fifo) = spawn_paused_merge(&root.0, &bare, &db)?;

    let edit_out = anvil_cmd(None, &root.0, &db, &["pr", "edit", "demo", "1", "--draft"])
        .env("ANVIL_PR_LOCK_TIMEOUT_MS", "80")
        .output()?;
    std::fs::write(&resume_fifo, b"go")?;

    assert!(!edit_out.status.success(), "contended edit must fail on lock timeout");
    let edit_err = String::from_utf8_lossy(&edit_out.stderr);
    assert!(
        edit_err.contains("timed out") && edit_err.contains("is busy"),
        "unexpected timeout stderr: {edit_err}"
    );
    let merge_out = merge_child.wait_with_output()?;
    ensure!(
        merge_out.status.success(),
        "merge failed after edit timeout: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    Ok(())
}

#[test]
fn missing_pr_merge_and_edit_do_not_create_lock_files() -> Result<()> {
    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-no-orphan-locks-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let db = root.0.join("db").to_string_lossy().into_owned();
    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "absent", "123"]).output()?;
    assert!(!merge_out.status.success(), "pr merge absent 123 must fail");

    let edit_out = anvil_cmd(None, &root.0, &db, &["pr", "edit", "absent", "123", "--draft"]).output()?;
    assert!(!edit_out.status.success(), "pr edit absent 123 must fail");

    assert!(
        !root.0.join("db.pr-locks").exists(),
        "failed requests for missing PRs must not create db.pr-locks"
    );
    Ok(())
}

fn seed_closed_v1_import(
    tag: &str,
    pr_number: i64,
    branch: &str,
    title: &str,
) -> Result<(TempDir, PathBuf, String, PathBuf)> {
    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-{tag}-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let bare = root.0.join("demo.git");
    let db = root.0.join("db").to_string_lossy().into_owned();
    let old_db = root.0.join("old.db");
    seed_repo_and_pr(&root.0, &bare, &db)?;

    let conn = rusqlite::Connection::open(&old_db)?;
    conn.execute_batch(
        "CREATE TABLE issues(fleet, number, title, body, state, labels, created, updated, closed);
         CREATE TABLE issue_comments(id, fleet, number, author, body, at);
         CREATE TABLE prs(fleet, number, issue, branch, base, title, body, head_sha, state, labels, merge_sha, created, updated, merged);",
    )?;
    conn.execute(
        "INSERT INTO prs VALUES('demo', ?1, NULL, ?2, 'staging', ?3, '', 'abc', 'closed', '[]', NULL, 1, 1, NULL)",
        rusqlite::params![pr_number, branch, title],
    )?;
    Ok((root, bare, db, old_db))
}

fn fetch_pr_json(root: &Path, db: &str, number: u64) -> Result<serde_json::Value> {
    let list_out = anvil_cmd(None, root, db, &["--json", "pr", "ls", "demo", "--all"]).output()?;
    ensure!(list_out.status.success(), "pr ls failed");
    let prs: serde_json::Value = serde_json::from_slice(&list_out.stdout)?;
    prs.as_array()
        .and_then(|arr| arr.iter().find(|p| p.get("number") == Some(&serde_json::json!(number))))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("missing PR #{number}"))
}

#[test]
fn pre_receive_hook_import_drover_for_same_pr_fails_fast_and_aborts_merge() -> Result<()> {
    let (root, bare, db, old_db) = seed_closed_v1_import("hook-import-abort", 1, "feat", "test")?;
    let before_sha = run_git(Some(&bare), &["rev-parse", "staging"])?;

    let script = format!(
        "#!/bin/sh\nexec '{}' --forge-dir '{}' --db '{}' import-drover '{}'\n",
        env!("CARGO_BIN_EXE_anvil"),
        root.0.display(),
        db,
        old_db.display(),
    );
    write_hook(&bare, &script)?;

    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "demo", "1"]).output()?;
    assert!(!merge_out.status.success(), "merge must fail when pre-receive fails");
    let merge_err = String::from_utf8_lossy(&merge_out.stderr);
    assert!(
        merge_err.contains("is busy"),
        "expected busy hook error, got: {merge_err}"
    );
    assert_eq!(run_git(Some(&bare), &["rev-parse", "staging"])?, before_sha);

    let pr = fetch_pr_json(&root.0, &db, 1)?;
    assert_eq!(pr.get("state"), Some(&serde_json::json!("open")));
    assert_eq!(pr.get("merge_sha"), Some(&serde_json::Value::Null));
    Ok(())
}

#[test]
fn pre_receive_hook_ignoring_import_drover_failure_still_merges_consistently() -> Result<()> {
    let (root, bare, db, old_db) = seed_closed_v1_import("hook-import-ignore", 1, "feat", "test")?;
    let err_log = root.0.join("hook-import-err.txt");

    let script = format!(
        "#!/bin/sh\n'{}' --forge-dir '{}' --db '{}' import-drover '{}' >/dev/null 2>'{}'\n\
         if [ $? -eq 0 ]; then exit 1; fi\nexit 0\n",
        env!("CARGO_BIN_EXE_anvil"),
        root.0.display(),
        db,
        old_db.display(),
        err_log.display(),
    );
    write_hook(&bare, &script)?;

    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "demo", "1"]).output()?;
    ensure!(
        merge_out.status.success(),
        "merge failed when pre-receive ignored busy import: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    let hook_stderr = std::fs::read_to_string(&err_log)?;
    assert!(
        hook_stderr.contains("is busy"),
        "expected busy error, got: {hook_stderr}"
    );

    let after_sha = run_git(Some(&bare), &["rev-parse", "staging"])?;
    let pr = fetch_pr_json(&root.0, &db, 1)?;
    assert_eq!(pr.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(pr.get("merge_sha"), Some(&serde_json::json!(after_sha)));
    Ok(())
}

#[test]
fn cross_process_pr_merge_and_import_drover_serialize() -> Result<()> {
    let (root, bare, db, old_db) = seed_closed_v1_import("import-race", 1, "feat", "test")?;
    let (merge_child, resume_fifo) = spawn_paused_merge(&root.0, &bare, &db)?;

    let (import_tx, import_rx) = mpsc::channel();
    let import_child = anvil_cmd(None, &root.0, &db, &["import-drover", &old_db.to_string_lossy()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let import_thread = std::thread::spawn(move || drop(import_tx.send(import_child.wait_with_output())));

    let blocked = import_rx.recv_timeout(Duration::from_millis(150)).is_err();
    std::fs::write(&resume_fifo, b"go")?;
    assert!(blocked, "import-drover exited while pr merge was paused in pre-receive");

    let merge_out = merge_child.wait_with_output()?;
    let import_out = import_rx.recv_timeout(Duration::from_secs(30))??;
    import_thread
        .join()
        .map_err(|_| anyhow::anyhow!("import waiter panicked"))?;

    ensure!(
        merge_out.status.success(),
        "pr merge failed: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    assert!(!import_out.status.success(), "import over merged PR must fail");
    let import_err = String::from_utf8_lossy(&import_out.stderr);
    assert!(
        import_err.contains("merged PR"),
        "unexpected import stderr: {import_err}"
    );

    let after_sha = run_git(Some(&bare), &["rev-parse", "staging"])?;
    let pr = fetch_pr_json(&root.0, &db, 1)?;
    assert_eq!(pr.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(pr.get("merge_sha"), Some(&serde_json::json!(after_sha)));
    assert_single_lock_dir(&root.0)
}

#[test]
fn pre_receive_hook_import_drover_for_other_pr_succeeds() -> Result<()> {
    let (root, bare, db, old_db) = seed_closed_v1_import("hook-import-other", 2, "staging", "imported pr 2")?;
    create_pr_cli(&root.0, &db, "staging", "second pr")?;

    let script = format!(
        "#!/bin/sh\nexec '{}' --forge-dir '{}' --db '{}' import-drover '{}' >/dev/null\n",
        env!("CARGO_BIN_EXE_anvil"),
        root.0.display(),
        db,
        old_db.display(),
    );
    write_hook(&bare, &script)?;

    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "demo", "1"]).output()?;
    ensure!(
        merge_out.status.success(),
        "merge failed when pre-receive imported unrelated PR #2: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );

    let after_sha = run_git(Some(&bare), &["rev-parse", "staging"])?;
    let pr1 = fetch_pr_json(&root.0, &db, 1)?;
    let pr2 = fetch_pr_json(&root.0, &db, 2)?;
    assert_eq!(pr1.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(pr1.get("merge_sha"), Some(&serde_json::json!(after_sha)));
    assert_eq!(pr2.get("state"), Some(&serde_json::json!("closed")));
    assert_eq!(pr2.get("title"), Some(&serde_json::json!("imported pr 2")));
    assert_single_lock_dir(&root.0)
}

fn seed_bulk_v1_prs(v1_db: &Path, count: i64, pr1_state: &str, title: &str) -> Result<()> {
    drop(std::fs::remove_file(v1_db));
    let conn = rusqlite::Connection::open(v1_db)?;
    conn.execute_batch(
        "CREATE TABLE issues(fleet, number, title, body, state, labels, created, updated, closed);
         CREATE TABLE issue_comments(id, fleet, number, author, body, at);
         CREATE TABLE prs(fleet, number, issue, branch, base, title, body, head_sha, state, labels, merge_sha, created, updated, merged);",
    )?;
    let mut stmt = conn.prepare(
        "INSERT INTO prs VALUES('demo', ?1, NULL, ?2, 'staging', ?3, '', 'abc', ?4, '[]', NULL, 1, 1, NULL)",
    )?;
    for n in 1..=count {
        let state = if n == 1 { pr1_state } else { "open" };
        let branch = if n == 1 {
            "feat".to_string()
        } else {
            format!("feat-{n}")
        };
        stmt.execute(rusqlite::params![n, branch, title, state])?;
    }
    Ok(())
}

fn anvil_with_fd_limit(fd_limit: u32, root: &Path, db: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(format!("ulimit -Sn {fd_limit} && exec \"$@\""))
        .arg("--")
        .arg(env!("CARGO_BIN_EXE_anvil"))
        .args(["--forge-dir", &root.to_string_lossy(), "--db", db])
        .args(args);
    cmd
}

#[test]
fn reimport_many_open_prs_succeeds_under_reduced_fd_limit() -> Result<()> {
    const PR_COUNT: i64 = 256;
    const FD_LIMIT: u32 = 128;

    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-fd-limit-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let db = root.0.join("db").to_string_lossy().into_owned();
    let v1_db = root.0.join("v1.db");
    seed_bulk_v1_prs(&v1_db, PR_COUNT, "open", "bulk title")?;
    let v1_arg = v1_db.to_string_lossy().into_owned();

    // Initial import and immediate re-import under a soft FD limit well below PR_COUNT.
    for pass in ["initial", "reimport"] {
        let out = anvil_with_fd_limit(FD_LIMIT, &root.0, &db, &["import-drover", &v1_arg]).output()?;
        ensure!(
            out.status.success(),
            "{pass} import failed under ulimit -Sn {FD_LIMIT}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Pre-create per-PR lock files for every PR so probing must open, lock, and close all 256 files.
    let demo_locks = root.0.join("db.pr-locks").join("demo");
    std::fs::create_dir_all(&demo_locks)?;
    for n in 1..=PR_COUNT {
        std::fs::File::create(demo_locks.join(format!("{n}.lock")))?;
    }

    let out = anvil_with_fd_limit(FD_LIMIT, &root.0, &db, &["import-drover", &v1_arg]).output()?;
    ensure!(
        out.status.success(),
        "re-import with existing lock files failed under ulimit -Sn {FD_LIMIT}: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let list_out = anvil_cmd(None, &root.0, &db, &["--json", "pr", "ls", "demo", "--all"]).output()?;
    ensure!(list_out.status.success(), "pr ls failed");
    let prs: serde_json::Value = serde_json::from_slice(&list_out.stdout)?;
    assert_eq!(prs.as_array().map(Vec::len), Some(256));
    assert_single_lock_dir(&root.0)
}

#[test]
fn large_reimport_under_reduced_fd_limit_serializes_with_merge_atomically() -> Result<()> {
    const PR_COUNT: i64 = 256;
    const FD_LIMIT: u32 = 128;

    let root = TempDir(std::env::temp_dir().join(format!("anvil-cli-fd-race-{}", std::process::id())));
    drop(std::fs::remove_dir_all(&root.0));
    std::fs::create_dir_all(&root.0)?;

    let bare = root.0.join("demo.git");
    let db = root.0.join("db").to_string_lossy().into_owned();
    let v1_db = root.0.join("v1.db");
    seed_repo_and_pr(&root.0, &bare, &db)?;
    seed_bulk_v1_prs(&v1_db, PR_COUNT, "open", "before-merge")?;
    let v1_arg = v1_db.to_string_lossy().into_owned();
    let seed_out = anvil_with_fd_limit(FD_LIMIT, &root.0, &db, &["import-drover", &v1_arg]).output()?;
    ensure!(
        seed_out.status.success(),
        "initial bulk import failed: {}",
        String::from_utf8_lossy(&seed_out.stderr)
    );

    // Next snapshot closes PR #1 and edits PRs #2..#256; must wait for PR #1 merge and roll back atomically.
    seed_bulk_v1_prs(&v1_db, PR_COUNT, "closed", "after-import")?;
    let (merge_child, resume_fifo) = spawn_paused_merge(&root.0, &bare, &db)?;

    let (import_tx, import_rx) = mpsc::channel();
    let import_child = anvil_with_fd_limit(FD_LIMIT, &root.0, &db, &["import-drover", &v1_arg])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let import_thread = std::thread::spawn(move || drop(import_tx.send(import_child.wait_with_output())));

    let blocked = import_rx.recv_timeout(Duration::from_millis(150)).is_err();
    std::fs::write(&resume_fifo, b"go")?;
    assert!(
        blocked,
        "bulk import exited while PR #1 merge was paused in pre-receive"
    );

    let merge_out = merge_child.wait_with_output()?;
    let import_out = import_rx.recv_timeout(Duration::from_secs(30))??;
    import_thread
        .join()
        .map_err(|_| anyhow::anyhow!("import waiter panicked"))?;

    ensure!(
        merge_out.status.success(),
        "pr merge failed: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    assert!(!import_out.status.success(), "bulk import over merged PR #1 must fail");
    let import_err = String::from_utf8_lossy(&import_out.stderr);
    assert!(
        import_err.contains("merged PR"),
        "unexpected bulk import stderr: {import_err}"
    );

    let pr1 = fetch_pr_json(&root.0, &db, 1)?;
    let pr256 = fetch_pr_json(&root.0, &db, 256)?;
    assert_eq!(pr1.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(pr256.get("title"), Some(&serde_json::json!("before-merge")));
    assert_single_lock_dir(&root.0)
}
