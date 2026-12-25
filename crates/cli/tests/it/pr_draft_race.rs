use crate::support::{git, stdout, write_script, TempDir};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

pub fn anvil_cmd(cwd: Option<&Path>, root: &Path, db: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anvil"));
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.args(["--forge-dir", &root.to_string_lossy(), "--db", db])
        .args(args);
    cmd
}

pub fn seeded(name: &str) -> Result<(TempDir, PathBuf, String)> {
    let root = TempDir::new(name)?;
    let (work, bare) = (root.0.join("w"), root.0.join("demo.git"));
    let db = root.0.join("db").to_string_lossy().into_owned();
    std::fs::create_dir_all(&work)?;
    git(&work, &["init", "-q", "-b", "staging"])?;
    git(&work, &["commit", "-qm", "root", "--allow-empty"])?;
    git(&work, &["checkout", "-qb", "feat"])?;
    std::fs::write(work.join("file"), "feat\n")?;
    git(&work, &["add", "file"])?;
    git(&work, &["commit", "-qm", "change"])?;
    git(&work, &["clone", "-q", "--bare", ".", &bare.to_string_lossy()])?;
    create_pr_cli(&root.0, &db, "feat", "test")?;
    Ok((root, bare, db))
}

#[derive(Clone, Copy)]
enum RaceVariant {
    SameForge,
    SeparateForge,
    RelativeUriAlias,
    AbsoluteUriAlias,
}

fn race_args(root: &Path, db_abs: &str, variant: RaceVariant) -> Result<(Option<PathBuf>, String, PathBuf, String)> {
    let (forge, db) = (root.to_path_buf(), db_abs.to_string());
    Ok(match variant {
        RaceVariant::SameForge => (None, db.clone(), forge, db),
        RaceVariant::SeparateForge => {
            let other = root.join("other");
            std::fs::create_dir_all(&other)?;
            git(&other, &["init", "-q", "--bare", "demo.git"])?;
            (None, db.clone(), other, db)
        }
        RaceVariant::RelativeUriAlias => (Some(forge.clone()), "db".to_string(), forge, "file:db".to_string()),
        RaceVariant::AbsoluteUriAlias => (Some(forge.clone()), db, forge, format!("file://{db_abs}?mode=rwc")),
    })
}

fn assert_single_lock_dir(root: &Path) -> Result<()> {
    let mut lock_dirs = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        assert!(!name.starts_with("file:"), "SQLite URI became a literal path: {name}");
        if name.ends_with(".pr-locks") {
            lock_dirs.push(name);
        }
    }
    assert_eq!(lock_dirs, vec!["db.pr-locks"]);
    Ok(())
}

fn assert_race_outputs(root: &Path, db_abs: &str, merge_out: &Output, edit_out: &Output) -> Result<()> {
    let merged: serde_json::Value = serde_json::from_str(&stdout("pr merge", merge_out)?)?;
    assert_eq!(merged.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(merged.get("draft"), Some(&serde_json::json!(false)));

    assert!(
        !edit_out.status.success(),
        "pr edit --draft must fail once the serialized merge completed: {}",
        String::from_utf8_lossy(&edit_out.stdout)
    );
    let edit_err = String::from_utf8_lossy(&edit_out.stderr);
    assert!(edit_err.contains("merged"), "unexpected edit stderr: {edit_err}");

    let prs = list_prs(root, db_abs)?;
    assert_eq!(prs.pointer("/0/state"), Some(&serde_json::json!("merged")));
    assert_eq!(prs.pointer("/0/draft"), Some(&serde_json::json!(false)));
    assert_single_lock_dir(root)
}

fn run_cross_process_draft_race(tag: &str, variant: RaceVariant) -> Result<()> {
    let (root, bare, db_abs) = seeded(&format!("draft-race-{tag}"))?;
    let (cwd, merge_db, edit_forge, edit_db) = race_args(&root.0, &db_abs, variant)?;

    let (merge_child, resume_fifo) = spawn_paused_merge(cwd.as_deref(), &root.0, &bare, &merge_db)?;

    let (edit_tx, edit_rx) = mpsc::channel();
    let edit = ["pr", "edit", "demo", "1", "--draft"];
    let edit_child = anvil_cmd(cwd.as_deref(), &edit_forge, &edit_db, &edit)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let edit_thread = std::thread::spawn(move || drop(edit_tx.send(edit_child.wait_with_output())));

    let edit_blocked = edit_rx.recv_timeout(Duration::from_millis(150)).is_err();
    std::fs::write(&resume_fifo, b"go")?;
    assert!(
        edit_blocked,
        "pr edit --draft exited while pr merge was paused in pre-receive"
    );

    let merge_out = merge_child.wait_with_output()?;
    let edit_out = edit_rx.recv_timeout(Duration::from_secs(30))??;
    let joined = edit_thread.join();
    joined.map_err(|_| anyhow::anyhow!("edit waiter panicked"))?;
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

fn list_prs(root: &Path, db: &str) -> Result<serde_json::Value> {
    let out = anvil_cmd(None, root, db, &["--json", "pr", "ls", "demo", "--all"]).output()?;
    Ok(serde_json::from_str(&stdout("pr ls", &out)?)?)
}

fn create_pr_cli(root: &Path, db: &str, head: &str, title: &str) -> Result<()> {
    let pr = ["--head", head, "--base", "staging", "--title", title];
    let out = anvil_cmd(None, root, db, &["pr", "create", "demo"]).args(pr).output()?;
    stdout("pr create", &out).map(drop)
}

#[test]
fn pre_receive_hook_edits_other_pr_during_merge_without_deadlock() -> Result<()> {
    let (root, bare, db) = seeded("hook-other-pr")?;
    create_pr_cli(&root.0, &db, "staging", "second pr")?;

    let script = format!(
        "#!/bin/sh\nexec '{}' --forge-dir '{}' --db '{}' pr edit demo 2 --title updated >/dev/null\n",
        env!("CARGO_BIN_EXE_anvil"),
        root.0.display(),
        db,
    );
    write_script(&bare.join("hooks/pre-receive"), &script)?;

    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "demo", "1"]).output()?;
    stdout("merge while pre-receive edits PR #2", &merge_out)?;

    let prs = list_prs(&root.0, &db)?;
    let find = |number: u64| {
        let mut all = prs.as_array().into_iter().flatten();
        all.find(|p| p.get("number") == Some(&serde_json::json!(number)))
            .ok_or_else(|| anyhow::anyhow!("missing PR #{number}"))
    };
    let (pr1, pr2) = (find(1)?, find(2)?);
    assert_eq!(pr1.get("state"), Some(&serde_json::json!("merged")));
    assert_eq!(pr2.get("state"), Some(&serde_json::json!("open")));
    assert_eq!(pr2.get("title"), Some(&serde_json::json!("updated")));
    assert_single_lock_dir(&root.0)
}

#[test]
fn pre_receive_hook_editing_same_pr_fails_fast_without_deadlock() -> Result<()> {
    let (root, bare, db) = seeded("hook-same-pr")?;
    let err_log = root.0.join("hook-edit-err.txt");

    let script = format!(
        "#!/bin/sh\n'{}' --forge-dir '{}' --db '{}' pr edit demo 1 --title reentrant >/dev/null 2>'{}'\n\
         if [ $? -eq 0 ]; then exit 1; fi\nexit 0\n",
        env!("CARGO_BIN_EXE_anvil"),
        root.0.display(),
        db,
        err_log.display(),
    );
    write_script(&bare.join("hooks/pre-receive"), &script)?;

    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "demo", "1"]).output()?;
    stdout("merge while pre-receive edits the same PR", &merge_out)?;
    let hook_stderr = std::fs::read_to_string(&err_log)?;
    assert!(hook_stderr.contains("is busy"), "unexpected hook stderr: {hook_stderr}");
    Ok(())
}

fn spawn_paused_merge(cwd: Option<&Path>, root: &Path, bare: &Path, db: &str) -> Result<(Child, PathBuf)> {
    let (paused, resume) = (root.join("paused.fifo"), root.join("resume.fifo"));
    stdout("mkfifo", &Command::new("mkfifo").args([&paused, &resume]).output()?)?;
    let (say, wait) = (paused.display(), resume.display());
    let script = format!("#!/bin/sh\nprintf 'paused\\n' > '{say}'\ncat '{wait}' > /dev/null\n");
    write_script(&bare.join("hooks/pre-receive"), &script)?;

    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || drop(tx.send(std::fs::read(&paused))));
    let merge_child = anvil_cmd(cwd, root, db, &["pr", "merge", "demo", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    rx.recv_timeout(Duration::from_secs(30))
        .map_err(|_| anyhow::anyhow!("timed out waiting for pre-receive hook"))??;
    reader.join().map_err(|_| anyhow::anyhow!("fifo reader panicked"))?;
    Ok((merge_child, resume))
}

#[test]
fn cross_process_pr_edit_respects_lock_timeout_env() -> Result<()> {
    let (root, bare, db) = seeded("lock-timeout")?;
    let (merge_child, resume_fifo) = spawn_paused_merge(None, &root.0, &bare, &db)?;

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
    stdout("merge after edit timeout", &merge_out).map(drop)
}

#[test]
fn missing_pr_merge_and_edit_do_not_create_lock_files() -> Result<()> {
    let root = TempDir::new("no-orphan-locks")?;

    let db = root.0.join("db").to_string_lossy().into_owned();
    let merge_out = anvil_cmd(None, &root.0, &db, &["pr", "merge", "absent", "123"]).output()?;
    assert!(!merge_out.status.success(), "pr merge absent 123 must fail");

    let edit_out = anvil_cmd(None, &root.0, &db, &["pr", "edit", "absent", "123", "--draft"]).output()?;
    assert!(!edit_out.status.success(), "pr edit absent 123 must fail");

    let locks = root.0.join("db.pr-locks");
    assert!(!locks.exists(), "missing PRs must not create locks");
    Ok(())
}
