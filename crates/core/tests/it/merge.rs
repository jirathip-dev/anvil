//! How `merge_pr` lands a PR: feature branches squash into one commit as the host identity with AI trailers
//! stripped; `staging -> main` promotions keep full ancestry with a `--no-ff` merge commit.

use super::support::git;
use anvil_core::git::{self, CommitIdentity};
use anvil_core::AnvilService;
use anyhow::{ensure, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    base: PathBuf,
    forge: PathBuf,
    work: PathBuf,
    svc: AnvilService,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.base));
    }
}

const AI_TRAILERS: &str = "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>\n\
                           Co-authored-by: Codex <codex@openai.com>";

fn init_work_repo(svc: &AnvilService, forge: &Path, work: &Path) -> Result<()> {
    svc.create_repo("demo", "staging", "test")?;
    std::fs::create_dir_all(work)?;
    let origin = forge.join("demo.git").to_string_lossy().into_owned();
    for args in [
        &["init", "-q", "-b", "staging"][..],
        &["config", "user.name", "Agent"],
        &["config", "user.email", "agent@local"],
        &["remote", "add", "origin", &origin],
    ] {
        git(work, args)?;
    }
    commit(work, "a.txt", "base")?;
    git(work, &["push", "-q", "origin", "staging"])?;
    Ok(())
}

/// A `demo` repo with `staging` and `main` seeded, and a three-commit `feat/1` pushed and checked out in `work`.
fn fixture(tag: &str) -> Result<Fixture> {
    let base = std::env::temp_dir().join(format!("anvil-merge-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    let (forge, work) = (base.join("forge"), base.join("work"));
    let svc = AnvilService::open_memory(forge.clone())?;
    init_work_repo(&svc, &forge, &work)?;
    push_internal(&work, "staging:main")?;
    git(&work, &["checkout", "-q", "-b", "feat/1"])?;
    commit(&work, "b.txt", &format!("add b\n\nwhy b\n\n{AI_TRAILERS}"))?;
    commit(&work, "c.txt", "add c\n\nCo-Authored-By: Jane Doe <jane@example.com>")?;
    commit(&work, "d.txt", &format!("add d\n\n{AI_TRAILERS}"))?;
    git(&work, &["push", "-q", "-u", "origin", "feat/1"])?;
    Ok(Fixture { base, forge, work, svc })
}

fn commit(work: &Path, file: &str, message: &str) -> Result<()> {
    std::fs::write(work.join(file), message)?;
    git(work, &["add", "-A"])?;
    git(work, &["commit", "-qm", message])?;
    Ok(())
}

/// Push past the protection hook the way anvil's own merge does.
fn push_internal(work: &Path, refspec: &str) -> Result<()> {
    let out = Command::new("git")
        .current_dir(work)
        .env("ANVIL_INTERNAL_MERGE", "1")
        .args(["push", "-q", "origin", refspec])
        .output()?;
    ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    Ok(())
}

fn show(fx: &Fixture, format: &str, rev: &str) -> Result<String> {
    git(&fx.work, &["fetch", "-q", "origin"])?;
    git(&fx.work, &["log", "-1", &format!("--format={format}"), rev])
}

#[test]
fn feature_pr_squashes_into_one_clean_commit_as_host_identity() -> Result<()> {
    let fx = fixture("squash")?;
    let before = show(&fx, "%H", "origin/staging")?;
    let issue = fx.svc.create_issue("demo", "Add files", "", &[], "test")?;
    let pr = fx.svc.create_pr(
        "demo",
        Some(issue.number),
        "feat/1",
        "staging",
        "Add b, c and d",
        "",
        false,
        "test",
    )?;
    let merged = fx.svc.merge_pr("demo", pr.number, false, "test")?;

    let head = show(&fx, "%H", "origin/staging")?;
    assert_eq!(merged.merge_sha.as_deref(), Some(head.as_str()));
    // One commit, one parent: the old staging tip. None of the feature commits are in staging's history.
    assert_eq!(show(&fx, "%P", "origin/staging")?, before);
    assert_eq!(
        git(&fx.work, &["rev-list", "--count", &format!("{before}..origin/staging")])?,
        "1"
    );
    assert_eq!(git(&fx.work, &["diff", "origin/staging", &pr.head_sha])?, "");

    let host = CommitIdentity::from_host();
    let expect = format!("{} <{}>", host.name, host.email);
    assert_eq!(show(&fx, "%an <%ae>", "origin/staging")?, expect);
    assert_eq!(show(&fx, "%cn <%ce>", "origin/staging")?, expect);

    let body = show(&fx, "%B", "origin/staging")?;
    assert_eq!(
        body,
        format!(
            "Add b, c and d (#{})\n\n* add b\n\n  why b\n\n* add c\n\n  Co-Authored-By: Jane Doe <jane@example.com>\n\n* add d",
            issue.number
        )
    );
    for ai in ["Claude", "Codex", "anthropic", "openai"] {
        assert!(!body.contains(ai), "`{ai}` left in squash message: {body}");
    }
    Ok(())
}

#[test]
fn squash_title_falls_back_to_pr_number() -> Result<()> {
    let fx = fixture("prnum")?;
    let pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Unlinked", "", false, "test")?;
    fx.svc.merge_pr("demo", pr.number, false, "test")?;
    assert_eq!(show(&fx, "%s", "origin/staging")?, format!("Unlinked (#{})", pr.number));
    Ok(())
}

#[test]
fn merge_branch_commits_as_the_given_identity() -> Result<()> {
    let fx = fixture("ident")?;
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let who = CommitIdentity {
        name: "Host Owner".into(),
        email: "owner@example.com".into(),
    };
    let sha = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &[])?;
    assert_eq!(
        show(&fx, "%H %an <%ae> %cn <%ce>", "origin/staging")?,
        format!("{sha} Host Owner <owner@example.com> Host Owner <owner@example.com>")
    );
    Ok(())
}

#[test]
fn merge_branch_ignores_a_same_named_tag_after_branch_deletion() -> Result<()> {
    let fx = fixture("tag-fallback")?;
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let bare = fx.forge.join("demo.git");
    let staging = || git(&bare, &["rev-parse", "refs/heads/staging"]);
    let before = staging()?;
    git(&bare, &["tag", "feat/1", &head])?;
    git(&bare, &["update-ref", "-d", "refs/heads/feat/1"])?;
    let who = CommitIdentity::from_host();
    let res = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &[]);
    assert!(res.is_err(), "merged from a tag: {res:?}");
    assert_eq!(staging()?, before);
    Ok(())
}

#[test]
fn merge_branch_rejects_a_deleted_base_branch_with_a_same_named_tag() -> Result<()> {
    let fx = fixture("base-tag-fallback")?;
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let bare = fx.forge.join("demo.git");
    git(&bare, &["tag", "staging", "refs/heads/staging"])?;
    git(&bare, &["update-ref", "-d", "refs/heads/staging"])?;
    let who = CommitIdentity::from_host();
    let res = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &[]);
    let err = res.err().map_or_default(|e| format!("{e:#}"));
    assert!(err.contains("base branch `staging` does not exist"), "{err}");
    assert!(git(&bare, &["rev-parse", "--verify", "-q", "refs/heads/staging"]).is_err());
    Ok(())
}

#[test]
fn merge_branch_pushes_the_merge_sha_despite_a_tag_named_head() -> Result<()> {
    let fx = fixture("head-tag")?;
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let bare = fx.forge.join("demo.git");
    git(&bare, &["update-ref", "refs/tags/HEAD", "refs/heads/staging"])?;
    let who = CommitIdentity::from_host();
    let sha = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &[])?;
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/staging"])?, sha);
    Ok(())
}

/// An already-up-to-date `--no-ff` merge yields the cloned base SHA; a tag named exactly that SHA must not redirect
/// the push to the tag's (unchecked) commit.
#[test]
fn merge_branch_pushes_the_merge_sha_despite_a_tag_named_like_it() -> Result<()> {
    let fx = fixture("sha-tag")?;
    let bare = fx.forge.join("demo.git");
    let before = git(&bare, &["rev-parse", "refs/heads/staging"])?;
    let unchecked = git(&fx.work, &["rev-parse", "HEAD"])?;
    git(
        &bare,
        &["-c", "advice.objectNameWarning=false", "tag", &before, &unchecked],
    )?;
    let who = CommitIdentity::from_host();
    let sha = git::merge_branch(&fx.forge, "demo", "main", &before, "staging", "Up to date", &who, &[])?;
    assert_eq!(sha, before);
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/staging"])?, sha);
    Ok(())
}

/// `staging` made a symbolic ref to `main`: a merge into `staging` must not advance production, either through
/// Anvil's merge or a direct push past the hook's bypass.
#[test]
fn merge_into_a_symbolic_base_leaves_production_and_the_pr_untouched() -> Result<()> {
    let fx = fixture("symbolic-base")?;
    let bare = fx.forge.join("demo.git");
    let main = || git(&bare, &["rev-parse", "refs/heads/main"]);
    let before = main()?;
    let pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Feature", "", false, "test")?;
    git(&bare, &["symbolic-ref", "refs/heads/staging", "refs/heads/main"])?;
    let err = fx.svc.merge_pr("demo", pr.number, false, "test").err();
    let err = err.map_or_default(|e| format!("{e:#}"));
    assert!(err.contains("symbolic ref"), "{err}");
    assert_eq!(main()?, before);
    let open = fx.svc.get_pr("demo", pr.number)?;
    assert_eq!(open.state, "open");
    assert!(open.merge_sha.is_none());
    let out = Command::new("git")
        .current_dir(&fx.work)
        .env("ANVIL_INTERNAL_MERGE", "1")
        .args(["push", "origin", "feat/1:refs/heads/staging"])
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("symbolic branch 'staging'"),
        "{stderr}"
    );
    assert_eq!(main()?, before);
    Ok(())
}

/// A hook rejection keeps its own message and is not reported as a moved base.
#[cfg(unix)]
#[test]
fn merge_branch_reports_the_real_push_failure() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture("hook-deny")?;
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let hook = fx.forge.join("demo.git/hooks/pre-receive.chained");
    std::fs::write(&hook, "#!/bin/sh\necho 'site policy says no' >&2\nexit 1\n")?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    let who = CommitIdentity::from_host();
    let res = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &[]);
    let err = res
        .err()
        .ok_or_else(|| anyhow::anyhow!("hook rejection must fail the merge"))?;
    assert!(!err.is::<git::BaseMoved>(), "{err:#}");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("site policy says no") && !msg.contains("moved or was deleted"),
        "{msg}"
    );
    Ok(())
}

/// Deletes `staging` in the bare repo right before receive-pack advertises refs, i.e. after the merge clone.
#[cfg(unix)]
#[test]
fn merge_branch_does_not_recreate_a_base_deleted_during_the_merge() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture("base-race")?;
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let bare = fx.forge.join("demo.git");
    let wrapper = fx.base.join("delete-then-receive");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\ngit --git-dir=\"$1\" update-ref -d refs/heads/staging || exit 1\nexec git-receive-pack \"$@\"\n",
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let env = [
        ("GIT_CONFIG_COUNT", std::ffi::OsStr::new("1")),
        ("GIT_CONFIG_KEY_0", std::ffi::OsStr::new("remote.origin.receivepack")),
        ("GIT_CONFIG_VALUE_0", wrapper.as_os_str()),
    ];
    let who = CommitIdentity::from_host();
    let res = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &env);
    let err = res
        .err()
        .ok_or_else(|| anyhow::anyhow!("merge into a deleted base must fail"))?;
    assert!(err.is::<git::BaseMoved>(), "{err:#}");
    assert!(format!("{err:#}").contains("moved or was deleted"), "{err:#}");
    assert!(git(&bare, &["rev-parse", "--verify", "-q", "refs/heads/staging"]).is_err());
    Ok(())
}

/// The head branch vanished after the service's live-head check, leaving a tag named `refs/heads/feat/1` at the
/// checked SHA. The merge fetch must not DWIM to that tag.
#[test]
fn merge_branch_rejects_a_head_replaced_by_a_ref_shaped_tag() -> Result<()> {
    let fx = fixture("head-tag-race")?;
    let bare = fx.forge.join("demo.git");
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let before = git(&bare, &["rev-parse", "refs/heads/staging"])?;
    git(
        &bare,
        &["update-ref", "refs/tags/refs/heads/feat/1", "refs/heads/feat/1"],
    )?;
    git(&bare, &["update-ref", "-d", "refs/heads/feat/1"])?;
    let who = CommitIdentity::from_host();
    let res = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &[]);
    let err = res
        .err()
        .ok_or_else(|| anyhow::anyhow!("merge of a deleted head must fail"))?;
    assert!(err.is::<git::HeadChanged>(), "{err:#}");
    assert!(format!("{err:#}").contains("feat/1"), "{err:#}");
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/staging"])?, before);
    Ok(())
}

/// `staging` moves while receive-pack runs (after the lease was checked client-side): the rejected push is a
/// retryable [`git::BaseMoved`] and the concurrent update survives.
#[cfg(unix)]
#[test]
fn merge_branch_reports_a_base_moved_at_receive_time() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture("receive-race")?;
    let bare = fx.forge.join("demo.git");
    let head = git(&fx.work, &["rev-parse", "HEAD"])?;
    let hook = bare.join("hooks/pre-receive.chained");
    std::fs::write(
        &hook,
        "#!/bin/sh\nunset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES\n\
         git update-ref refs/heads/staging refs/heads/feat/1 || exit 1\n",
    )?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    let who = CommitIdentity::from_host();
    let res = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, &[]);
    let err = res
        .err()
        .ok_or_else(|| anyhow::anyhow!("merge over a concurrent base update must fail"))?;
    assert!(err.is::<git::BaseMoved>(), "{err:#}");
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/staging"])?, head);
    Ok(())
}

#[test]
fn staging_to_main_promotion_keeps_full_ancestry() -> Result<()> {
    let fx = fixture("promote")?;
    let feat = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Feature", "", false, "test")?;
    fx.svc.merge_pr("demo", feat.number, false, "test")?;
    let staging = show(&fx, "%H", "origin/staging")?;
    let main_before = show(&fx, "%H", "origin/main")?;

    let promo = fx
        .svc
        .create_pr("demo", None, "staging", "main", "Promote", "", false, "test")?;
    let err = fx.svc.merge_pr("demo", promo.number, false, "test");
    assert!(err.is_err_and(|e| e.to_string().contains("allow_main")));
    let merged = fx.svc.merge_pr("demo", promo.number, true, "test")?;

    let main = show(&fx, "%H", "origin/main")?;
    assert_eq!(merged.merge_sha.as_deref(), Some(main.as_str()));
    assert_eq!(show(&fx, "%P", "origin/main")?, format!("{main_before} {staging}"));
    assert_eq!(
        show(&fx, "%s", "origin/main")?,
        format!("Merge PR #{}: Promote", promo.number)
    );
    git(&fx.work, &["merge-base", "--is-ancestor", &staging, "origin/main"])?;
    let host = CommitIdentity::from_host();
    assert_eq!(
        show(&fx, "%an <%ae>", "origin/main")?,
        format!("{} <{}>", host.name, host.email)
    );
    Ok(())
}

/// Event-driven pause gate for a `pre-receive.chained` hook backed by POSIX FIFOs (no polling or sleeps).
#[cfg(unix)]
struct PauseHook {
    resume_fifo: PathBuf,
    paused_rx: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    armed: bool,
}

#[cfg(unix)]
impl PauseHook {
    fn install(bare: &Path, dir: &Path, exit_code: u8) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let paused_fifo = dir.join("paused.fifo");
        let resume_fifo = dir.join("resume.fifo");
        let out = Command::new("mkfifo").args([&paused_fifo, &resume_fifo]).output()?;
        ensure!(
            out.status.success(),
            "mkfifo failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let hook = bare.join("hooks/pre-receive.chained");
        let script = format!(
            "#!/bin/sh\nprintf '1\\n' > '{}'\ncat '{}' > /dev/null\nexit {exit_code}\n",
            paused_fifo.display(),
            resume_fifo.display(),
        );
        std::fs::write(&hook, script)?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;

        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            drop(paused_tx.send(std::fs::read(&paused_fifo)));
        });
        Ok(Self {
            resume_fifo,
            paused_rx,
            reader: Some(reader),
            armed: false,
        })
    }

    fn wait_paused(&mut self, timeout: std::time::Duration) -> Result<()> {
        self.paused_rx
            .recv_timeout(timeout)
            .map_err(|_| anyhow::anyhow!("timed out waiting for pre-receive hook to pause"))??;
        if let Some(handle) = self.reader.take() {
            handle.join().map_err(|_| anyhow::anyhow!("fifo reader panicked"))?;
        }
        self.armed = true;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if self.armed {
            self.armed = false;
            std::fs::write(&self.resume_fifo, b"go")?;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for PauseHook {
    fn drop(&mut self) {
        drop(self.resume());
    }
}

/// Seed a file-backed `AnvilService` and bare repo for concurrent handle tests.
#[cfg(unix)]
fn file_backed_fixture(tag: &str) -> Result<(Fixture, PathBuf)> {
    let base = std::env::temp_dir().join(format!("anvil-merge-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    let (forge, work, db) = (base.join("forge"), base.join("work"), base.join("anvil.db"));
    let svc = AnvilService::open(forge.clone(), &db)?;
    init_work_repo(&svc, &forge, &work)?;
    git(&work, &["checkout", "-q", "-b", "feat/1"])?;
    commit(&work, "b.txt", "add b")?;
    git(&work, &["push", "-q", "-u", "origin", "feat/1"])?;
    Ok((Fixture { base, forge, work, svc }, db))
}

#[cfg(unix)]
type RaceOutcome = (
    Fixture,
    u64,
    Result<anvil_core::model::PullRequest>,
    Result<anvil_core::model::PullRequest>,
);

#[cfg(unix)]
#[derive(Clone, Copy)]
enum EditHandle {
    SameDb,
    SeparateForgeSymlink,
    SqliteUri,
}

#[cfg(unix)]
fn edit_target(fx: &Fixture, db: &Path, handle: EditHandle) -> Result<(PathBuf, PathBuf)> {
    match handle {
        EditHandle::SameDb => Ok((fx.forge.clone(), db.to_path_buf())),
        EditHandle::SeparateForgeSymlink => {
            let empty_forge = fx.base.join("empty-forge");
            std::fs::create_dir_all(&empty_forge)?;
            let db_link = fx.base.join("anvil-link.db");
            std::os::unix::fs::symlink(db, &db_link)?;
            Ok((empty_forge, db_link))
        }
        EditHandle::SqliteUri => Ok((
            fx.forge.clone(),
            PathBuf::from(format!("file://{}?mode=rwc", db.display())),
        )),
    }
}

/// Pause a merge inside `pre-receive.chained`, fire a concurrent draft edit, verify it blocks while the
/// merge holds the PR lock, then resume the hook and return both outcomes.
#[cfg(unix)]
fn run_merge_and_draft_race(tag: &str, hook_exit: u8, handle: EditHandle) -> Result<RaceOutcome> {
    use std::sync::mpsc;
    use std::time::Duration;

    let (fx, db) = file_backed_fixture(tag)?;
    let pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Race test", "", false, "test")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, hook_exit)?;

    let (merge_forge, merge_db) = (fx.forge.clone(), db.clone());
    let merge_thread = std::thread::spawn(move || -> Result<anvil_core::model::PullRequest> {
        let svc = AnvilService::open(merge_forge, &merge_db)?;
        svc.merge_pr("demo", pr.number, false, "merger")
    });

    hook.wait_paused(Duration::from_secs(30))?;

    let (edit_forge, edit_db) = edit_target(&fx, &db, handle)?;
    let (tx, rx) = mpsc::channel();
    let edit_thread = std::thread::spawn(move || {
        let res = AnvilService::open(edit_forge, &edit_db)
            .and_then(|svc| svc.update_pr("demo", pr.number, None, None, Some(true), "editor"));
        drop(tx.send(res));
    });

    // While the merge is paused inside `pre-receive`, the concurrent draft edit must stay blocked on the PR lock.
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "draft edit returned while merge was still in flight"
    );

    hook.resume()?;

    let merge_res = merge_thread
        .join()
        .map_err(|_| anyhow::anyhow!("merge thread panicked"))?;
    let edit_res = rx.recv_timeout(Duration::from_secs(30))?;
    edit_thread
        .join()
        .map_err(|_| anyhow::anyhow!("edit thread panicked"))?;
    Ok((fx, pr.number, merge_res, edit_res))
}

#[cfg(unix)]
fn assert_merge_won_over_draft_edit(
    svc: &AnvilService,
    pr_number: u64,
    merge_res: Result<anvil_core::model::PullRequest>,
    edit_res: Result<anvil_core::model::PullRequest>,
) -> Result<()> {
    let merged = merge_res?;
    assert_eq!(merged.state, "merged");
    assert!(!merged.draft, "merged PR must not have draft=true");

    let err = edit_res
        .err()
        .ok_or_else(|| anyhow::anyhow!("draft edit unexpectedly succeeded after merge"))?;
    assert!(err.to_string().contains("merged"), "{err}");

    let stored = svc.get_pr("demo", pr_number)?;
    assert_eq!(stored.state, "merged");
    assert!(!stored.draft);
    Ok(())
}

#[cfg(unix)]
#[test]
fn draft_edit_waits_for_in_flight_merge_and_fails_once_merged() -> Result<()> {
    let (fx, pr_number, merge_res, edit_res) =
        run_merge_and_draft_race("draft-race-merge-wins", 0, EditHandle::SameDb)?;
    assert_merge_won_over_draft_edit(&fx.svc, pr_number, merge_res, edit_res)
}

#[cfg(unix)]
#[test]
fn draft_edit_with_different_forge_dir_and_symlinked_db_waits_for_merge() -> Result<()> {
    let (fx, pr_number, merge_res, edit_res) =
        run_merge_and_draft_race("draft-race-diff-forge", 0, EditHandle::SeparateForgeSymlink)?;
    assert_merge_won_over_draft_edit(&fx.svc, pr_number, merge_res, edit_res)
}

#[cfg(unix)]
#[test]
fn draft_edit_via_sqlite_uri_waits_for_merge() -> Result<()> {
    let (fx, pr_number, merge_res, edit_res) = run_merge_and_draft_race("draft-race-uri", 0, EditHandle::SqliteUri)?;
    assert_merge_won_over_draft_edit(&fx.svc, pr_number, merge_res, edit_res)
}

#[cfg(unix)]
#[test]
fn draft_edit_succeeds_after_rejected_merge_releases_lock() -> Result<()> {
    let (fx, pr_number, merge_res, edit_res) =
        run_merge_and_draft_race("draft-race-merge-fails", 1, EditHandle::SameDb)?;
    assert!(merge_res.is_err(), "pre-receive exit 1 must fail the merge");

    let edited = edit_res?;
    assert_eq!(edited.state, "open");
    assert!(edited.draft);

    let blocked = fx.svc.merge_pr("demo", pr_number, false, "test");
    assert!(
        blocked.is_err_and(|e| e.is::<anvil_core::DraftMergeError>()),
        "PR marked draft after failed merge must block subsequent merges"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn in_memory_service_serializes_merge_and_draft_edit() -> Result<()> {
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let fx = Arc::new(fixture("draft-race-memory")?);
    let pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Mem race", "", false, "test")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, 0)?;

    let merge_fx = Arc::clone(&fx);
    let merge_thread = std::thread::spawn(move || merge_fx.svc.merge_pr("demo", pr.number, false, "merger"));
    hook.wait_paused(Duration::from_secs(30))?;

    let (tx, rx) = mpsc::channel();
    let edit_fx = Arc::clone(&fx);
    let edit_thread = std::thread::spawn(move || {
        drop(
            tx.send(
                edit_fx
                    .svc
                    .update_pr("demo", pr.number, None, None, Some(true), "editor"),
            ),
        );
    });

    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "in-memory draft edit returned while merge was still in flight"
    );
    hook.resume()?;

    let merge_res = merge_thread
        .join()
        .map_err(|_| anyhow::anyhow!("merge thread panicked"))?;
    let edit_res = rx.recv_timeout(Duration::from_secs(30))?;
    edit_thread
        .join()
        .map_err(|_| anyhow::anyhow!("edit thread panicked"))?;
    assert_merge_won_over_draft_edit(&fx.svc, pr.number, merge_res, edit_res)
}

#[cfg(unix)]
#[test]
fn shared_memory_uri_serializes_merge_and_draft_edit() -> Result<()> {
    use std::sync::mpsc;
    use std::time::Duration;

    let base = std::env::temp_dir().join(format!("anvil-merge-shared-mem-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    let (forge, work) = (base.join("forge"), base.join("work"));
    let uri = PathBuf::from(format!(
        "file:anvil_shared_mem_{}?mode=memory&cache=shared",
        std::process::id()
    ));
    let svc = AnvilService::open(forge.clone(), &uri)?;
    init_work_repo(&svc, &forge, &work)?;
    git(&work, &["checkout", "-q", "-b", "feat/1"])?;
    commit(&work, "b.txt", "add b")?;
    git(&work, &["push", "-q", "-u", "origin", "feat/1"])?;

    let pr = svc.create_pr("demo", None, "feat/1", "staging", "Shared mem race", "", false, "test")?;
    let mut hook = PauseHook::install(&forge.join("demo.git"), &base, 0)?;

    let (merge_forge, merge_uri) = (forge.clone(), uri.clone());
    let merge_thread = std::thread::spawn(move || -> Result<anvil_core::model::PullRequest> {
        AnvilService::open(merge_forge, &merge_uri)?.merge_pr("demo", pr.number, false, "merger")
    });
    hook.wait_paused(Duration::from_secs(30))?;

    let (tx, rx) = mpsc::channel();
    let edit_thread = std::thread::spawn(move || {
        let res = AnvilService::open(forge, &uri)
            .and_then(|edit_svc| edit_svc.update_pr("demo", pr.number, None, None, Some(true), "editor"));
        drop(tx.send(res));
    });

    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "shared-memory draft edit returned while merge was still in flight"
    );
    hook.resume()?;

    let merge_res = merge_thread
        .join()
        .map_err(|_| anyhow::anyhow!("merge thread panicked"))?;
    let edit_res = rx.recv_timeout(Duration::from_secs(30))?;
    edit_thread
        .join()
        .map_err(|_| anyhow::anyhow!("edit thread panicked"))?;
    let outcome = assert_merge_won_over_draft_edit(&svc, pr.number, merge_res, edit_res);
    drop(std::fs::remove_dir_all(&base));
    outcome
}

#[cfg(unix)]
#[test]
fn merge_of_one_pr_does_not_block_editing_another_pr_in_same_repo() -> Result<()> {
    use std::time::Duration;

    let (fx, db) = file_backed_fixture("per-pr-isolation")?;
    let pr1 = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "PR 1", "", false, "test")?;
    let pr2 = fx
        .svc
        .create_pr("demo", None, "staging", "staging", "PR 2", "", false, "test")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, 0)?;

    let (merge_forge, merge_db) = (fx.forge.clone(), db.clone());
    let merge_thread = std::thread::spawn(move || -> Result<anvil_core::model::PullRequest> {
        AnvilService::open(merge_forge, &merge_db)?.merge_pr("demo", pr1.number, false, "merger")
    });
    hook.wait_paused(Duration::from_secs(30))?;

    // While PR #1's merge is paused in `pre-receive`, editing PR #2 must complete immediately.
    let edited = AnvilService::open(fx.forge.clone(), &db)?.update_pr(
        "demo",
        pr2.number,
        Some("PR 2 updated"),
        None,
        Some(true),
        "editor",
    )?;
    assert_eq!(edited.title, "PR 2 updated");
    assert!(edited.draft);

    hook.resume()?;
    let merged = merge_thread
        .join()
        .map_err(|_| anyhow::anyhow!("merge thread panicked"))??;
    assert_eq!(merged.state, "merged");
    assert_eq!(fx.svc.get_pr("demo", pr2.number)?.title, "PR 2 updated");
    Ok(())
}

#[cfg(unix)]
#[test]
fn contended_pr_edit_times_out_for_file_backed_lock() -> Result<()> {
    use std::time::Duration;

    let (fx, db) = file_backed_fixture("file-lock-timeout")?;
    let pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Timeout test", "", false, "test")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, 0)?;

    let (merge_forge, merge_db) = (fx.forge.clone(), db.clone());
    let merge_thread = std::thread::spawn(move || -> Result<anvil_core::model::PullRequest> {
        AnvilService::open(merge_forge, &merge_db)?.merge_pr("demo", pr.number, false, "merger")
    });
    hook.wait_paused(Duration::from_secs(30))?;

    let bounded = AnvilService::open(fx.forge.clone(), &db)?.with_pr_lock_timeout(Duration::from_millis(80));
    let edit_err = bounded
        .update_pr("demo", pr.number, Some("late"), None, None, "editor")
        .err()
        .ok_or_else(|| anyhow::anyhow!("contended edit unexpectedly succeeded"))?;
    assert!(
        edit_err.is::<anvil_core::PrLockBusyError>(),
        "expected PrLockBusyError, got: {edit_err:#}"
    );

    hook.resume()?;
    let merged = merge_thread
        .join()
        .map_err(|_| anyhow::anyhow!("merge thread panicked"))??;
    assert_eq!(merged.state, "merged");
    Ok(())
}

#[cfg(unix)]
fn timed_memory_fixture(
    tag: &str,
    timeout: std::time::Duration,
    title: &str,
) -> Result<(std::sync::Arc<Fixture>, u64)> {
    let base = std::env::temp_dir().join(format!("anvil-merge-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    let (forge, work) = (base.join("forge"), base.join("work"));
    let svc = AnvilService::open_memory(forge.clone())?.with_pr_lock_timeout(timeout);
    init_work_repo(&svc, &forge, &work)?;
    git(&work, &["checkout", "-q", "-b", "feat/1"])?;
    commit(&work, "b.txt", "add b")?;
    git(&work, &["push", "-q", "-u", "origin", "feat/1"])?;
    let fx = std::sync::Arc::new(Fixture { base, forge, work, svc });
    let pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", title, "", false, "test")?;
    Ok((fx, pr.number))
}

#[cfg(unix)]
#[test]
fn contended_pr_edit_times_out_for_in_memory_lock() -> Result<()> {
    use std::sync::Arc;
    use std::time::Duration;

    let (fx, pr_num) = timed_memory_fixture("mem-lock-timeout", Duration::from_millis(80), "Mem timeout")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, 0)?;

    let merge_fx = Arc::clone(&fx);
    let merge_thread = std::thread::spawn(move || merge_fx.svc.merge_pr("demo", pr_num, false, "merger"));
    hook.wait_paused(Duration::from_secs(30))?;

    let edit_err = fx
        .svc
        .update_pr("demo", pr_num, Some("late"), None, None, "editor")
        .err()
        .ok_or_else(|| anyhow::anyhow!("contended in-memory edit unexpectedly succeeded"))?;
    assert!(
        edit_err.is::<anvil_core::PrLockBusyError>(),
        "expected PrLockBusyError, got: {edit_err:#}"
    );

    hook.resume()?;
    let merged = merge_thread
        .join()
        .map_err(|_| anyhow::anyhow!("merge thread panicked"))??;
    assert_eq!(merged.state, "merged");
    Ok(())
}

#[cfg(unix)]
#[test]
fn failed_pr_merge_and_edit_do_not_create_lock_files() -> Result<()> {
    let (fx, db) = file_backed_fixture("no-orphan-locks")?;
    let mut lock_dir = std::fs::canonicalize(&db)?.into_os_string();
    lock_dir.push(".pr-locks");
    let lock_dir = PathBuf::from(lock_dir);

    for (repo, number) in [("absent", 123_u64), ("demo", 999_u64)] {
        let merge_err = fx
            .svc
            .merge_pr(repo, number, false, "test")
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected merge of {repo} #{number} to fail"))?;
        assert!(merge_err.to_string().contains("not found"), "{merge_err:#}");

        let edit_err = fx
            .svc
            .update_pr(repo, number, Some("x"), None, Some(true), "test")
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected edit of {repo} #{number} to fail"))?;
        assert!(edit_err.to_string().contains("not found"), "{edit_err:#}");
        assert!(
            !lock_dir.exists(),
            "missing PR {repo} #{number} must not create {}",
            lock_dir.display()
        );
    }

    let draft_pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Draft", "", true, "test")?;
    let draft_err = fx
        .svc
        .merge_pr("demo", draft_pr.number, false, "test")
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected draft PR merge to fail"))?;
    assert!(draft_err.is::<anvil_core::DraftMergeError>(), "{draft_err:#}");
    assert!(!lock_dir.exists(), "rejected draft merge must not create lock dir");

    let main_pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "main", "Main PR", "", false, "test")?;
    let main_err = fx
        .svc
        .merge_pr("demo", main_pr.number, false, "test")
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected main PR merge without allow_main to fail"))?;
    assert!(main_err.to_string().contains("allow_main"), "{main_err:#}");
    assert!(!lock_dir.exists(), "rejected main merge must not create lock dir");

    fx.svc
        .update_pr("demo", draft_pr.number, None, None, Some(false), "test")?;
    let merged = fx.svc.merge_pr("demo", draft_pr.number, false, "test")?;
    assert_eq!(merged.state, "merged");
    assert!(lock_dir.join("demo").join(format!("{}.lock", draft_pr.number)).exists());
    assert!(!lock_dir.join("absent").exists());
    assert!(!lock_dir.join("demo/999.lock").exists());
    assert!(!lock_dir.join("demo").join(format!("{}.lock", main_pr.number)).exists());
    Ok(())
}

#[cfg(unix)]
struct SeededDb {
    forge: PathBuf,
    uri: PathBuf,
    svc: AnvilService,
    pr: u64,
}

#[cfg(unix)]
fn seed_repo_at(root: &Path, uri: PathBuf, title: &str) -> Result<SeededDb> {
    let (forge, work) = (root.join("forge"), root.join("work"));
    let svc = AnvilService::open(forge.clone(), &uri)?;
    init_work_repo(&svc, &forge, &work)?;
    git(&work, &["checkout", "-q", "-b", "feat/1"])?;
    commit(&work, "b.txt", "add b")?;
    git(&work, &["push", "-q", "-u", "origin", "feat/1"])?;
    let pr = svc.create_pr("demo", None, "feat/1", "staging", title, "", false, "test")?;
    Ok(SeededDb {
        forge,
        uri,
        svc,
        pr: pr.number,
    })
}

#[cfg(unix)]
fn assert_unrelated_dbs_unblocked_and_same_db_busy(
    db_a: &SeededDb,
    uri_a_alt: &Path,
    db_b: &SeededDb,
    db_c: SeededDb,
) -> Result<()> {
    let timeout = std::time::Duration::from_millis(80);
    // Unrelated shared and private in-memory databases with the same repo and PR number must not block.
    let edited_b = AnvilService::open(db_b.forge.clone(), &db_b.uri)?
        .with_pr_lock_timeout(timeout)
        .update_pr("demo", db_b.pr, Some("Edited DB B"), None, Some(true), "editor")?;
    assert_eq!((edited_b.title.as_str(), edited_b.draft), ("Edited DB B", true));
    assert_eq!(db_b.svc.get_pr("demo", db_b.pr)?.title, "Edited DB B");

    let edited_c = db_c.svc.with_pr_lock_timeout(timeout).update_pr(
        "demo",
        db_c.pr,
        Some("Edited DB C"),
        None,
        Some(true),
        "editor",
    )?;
    assert_eq!((edited_c.title.as_str(), edited_c.draft), ("Edited DB C", true));

    // Another connection to DB A (even with reordered URI query parameters) must still see the held lock.
    let busy_err = AnvilService::open(db_a.forge.clone(), uri_a_alt)?
        .with_pr_lock_timeout(timeout)
        .update_pr("demo", db_a.pr, Some("Blocked DB A"), None, None, "editor")
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected concurrent edit on same shared DB A to time out"))?;
    assert!(
        busy_err.is::<anvil_core::PrLockBusyError>(),
        "expected PrLockBusyError for same shared DB A, got: {busy_err:#}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn independent_in_memory_databases_do_not_share_pr_locks() -> Result<()> {
    use std::time::Duration;

    let pid = std::process::id();
    let base = std::env::temp_dir().join(format!("anvil-merge-mem-iso-{pid}"));
    drop(std::fs::remove_dir_all(&base));

    let uri_a = PathBuf::from(format!("file:anvil_iso_a_{pid}?mode=memory&cache=shared"));
    let uri_a_alt = PathBuf::from(format!("file:anvil_iso_a_{pid}?cache=shared&mode=memory"));
    let uri_b = PathBuf::from(format!("file:anvil_iso_b_{pid}?mode=memory&cache=shared"));

    let db_a = seed_repo_at(&base.join("db-a"), uri_a, "Iso PR")?;
    let db_b = seed_repo_at(&base.join("db-b"), uri_b, "Iso PR")?;
    let db_c = seed_repo_at(&base.join("db-c"), PathBuf::from(":memory:"), "Iso PR")?;
    assert_eq!((db_a.pr, db_b.pr, db_c.pr), (1, 1, 1));

    let mut hook = PauseHook::install(&db_a.forge.join("demo.git"), &base, 0)?;
    let (merge_forge, merge_uri, pr_a) = (db_a.forge.clone(), db_a.uri.clone(), db_a.pr);
    let merge_thread = std::thread::spawn(move || -> Result<anvil_core::model::PullRequest> {
        AnvilService::open(merge_forge, &merge_uri)?.merge_pr("demo", pr_a, false, "merger")
    });
    hook.wait_paused(Duration::from_secs(30))?;

    assert_unrelated_dbs_unblocked_and_same_db_busy(&db_a, &uri_a_alt, &db_b, db_c)?;

    hook.resume()?;
    let merged = merge_thread
        .join()
        .map_err(|_| anyhow::anyhow!("merge thread panicked"))??;
    assert_eq!(merged.state, "merged");
    assert_eq!(db_a.svc.get_pr("demo", db_a.pr)?.state, "merged");
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn approval_pins_both_commits_but_staging_can_advance() -> Result<()> {
    let fx = fixture("guarded")?;
    let svc = &fx.svc;
    let feature = svc.create_pr("demo", None, "feat/1", "staging", "Feature", "", false, "test")?;
    svc.merge_pr("demo", feature.number, false, "test")?;
    let head = show(&fx, "%H", "origin/staging")?;
    let base = show(&fx, "%H", "origin/main")?;
    let branch = format!("promotion/{head}");
    git(&fx.work, &["push", "origin", &format!("{head}:refs/heads/{branch}")])?;
    let pr = svc.create_pr("demo", None, &branch, "main", "Release", "", false, "test")?;
    let dir = fx.forge.join("demo.git");
    let policy = serde_json::json!({"github":"org/demo","ci":["ci.yml"],"nightly":[]});
    std::fs::write(dir.join("promotion.json"), policy.to_string())?;
    let approve = || svc.merge_snapshot("demo", pr.number, &head, &base);
    assert!(svc.merge_pr("demo", pr.number, true, "test").is_err());
    assert!(approve().is_err());
    let record = |time: u64, expected: &str| {
        std::fs::write(
            dir.join("promotion-ready.json"),
            serde_json::json!({
                "repo":"demo","head":head,"base":expected,"policy":policy,"validated_at":time,"runs":{"ci.yml":5}
            })
            .to_string(),
        )
    };
    let now = show(&fx, "%ct", "origin/staging")?.parse::<u64>()?;
    record(now, &base)?;
    assert!(approve().is_err());
    svc.set_check("demo", &head, "drover/checks", "pass", "ok", "test")?;
    record(0, &base)?;
    assert!(approve().is_err());
    record(now, &head)?;
    assert!(svc.merge_snapshot("demo", pr.number, &head, &head).is_err());
    record(now, &base)?;
    assert!(svc.merge_snapshot("demo", pr.number, &base, &base).is_err());
    git(&fx.work, &["checkout", "-B", "staging", "origin/staging"])?;
    commit(&fx.work, "later", "wait")?;
    push_internal(&fx.work, "staging:staging")?;
    assert!(push_internal(&fx.work, "staging:main").is_err());
    approve()?;
    assert_eq!(show(&fx, "%P", "origin/main")?, format!("{base} {head}"));
    assert_eq!(show(&fx, "%T", "origin/main")?, show(&fx, "%T", &head)?);
    Ok(())
}
