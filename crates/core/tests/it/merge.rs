use super::support::{git, init_work, temp_base};
use anvil_core::git::{self, CommitIdentity};
use anvil_core::AnvilService;
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    base: PathBuf,
    forge: PathBuf,
    work: PathBuf,
    svc: AnvilService,
}

impl Fixture {
    fn open_pr(&self, head: &str, base: &str, title: &str) -> Result<anvil_core::model::PullRequest> {
        self.svc.create_pr("demo", None, head, base, title, "", false, "test")
    }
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
    let origin = forge.join("demo.git").to_string_lossy().into_owned();
    init_work(work, "staging", &origin)?;
    commit(work, "a.txt", "base")?;
    git(work, &["push", "-q", "origin", "staging"])?;
    Ok(())
}

fn fixture(tag: &str) -> Result<Fixture> {
    let base = temp_base(tag);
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
    let pr = fx.open_pr("feat/1", "staging", "Unlinked")?;
    fx.svc.merge_pr("demo", pr.number, false, "test")?;
    assert_eq!(show(&fx, "%s", "origin/staging")?, format!("Unlinked (#{})", pr.number));
    Ok(())
}

#[test]
fn merge_branch_commits_as_the_given_identity() -> Result<()> {
    let fx = fixture("ident")?;
    git(
        &fx.forge.join("demo.git"),
        &["update-ref", "refs/tags/HEAD", "refs/heads/staging"],
    )?;
    let head = head_sha(&fx)?;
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

fn head_sha(fx: &Fixture) -> Result<String> {
    git(&fx.work, &["rev-parse", "HEAD"])
}

fn staging_sha(fx: &Fixture) -> Result<String> {
    git(&fx.forge.join("demo.git"), &["rev-parse", "refs/heads/staging"])
}

fn merge_feat(fx: &Fixture, env: &[(&str, &std::ffi::OsStr)]) -> Result<String> {
    let head = head_sha(fx)?;
    let who = CommitIdentity::from_host();
    git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who, env)
}

fn merge_feat_err(fx: &Fixture, env: &[(&str, &std::ffi::OsStr)]) -> Result<anyhow::Error> {
    merge_feat(fx, env).err().context("merge must fail")
}

#[cfg(unix)]
fn write_script(path: &Path, body: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[test]
fn merge_branch_rejects_a_deleted_base_branch_with_a_same_named_tag() -> Result<()> {
    let fx = fixture("base-tag-fallback")?;
    let bare = fx.forge.join("demo.git");
    git(&bare, &["tag", "staging", "refs/heads/staging"])?;
    git(&bare, &["update-ref", "-d", "refs/heads/staging"])?;
    let err = format!("{:#}", merge_feat_err(&fx, &[])?);
    assert!(err.contains("base branch `staging` does not exist"), "{err}");
    assert!(staging_sha(&fx).is_err());
    Ok(())
}

#[test]
fn merge_branch_pushes_the_merge_sha_despite_a_tag_named_like_it() -> Result<()> {
    let fx = fixture("sha-tag")?;
    let before = staging_sha(&fx)?;
    let tag = ["-c", "advice.objectNameWarning=false", "tag", &before, &head_sha(&fx)?];
    git(&fx.forge.join("demo.git"), &tag)?;
    let who = CommitIdentity::from_host();
    let sha = git::merge_branch(&fx.forge, "demo", "main", &before, "staging", "Up to date", &who, &[])?;
    assert_eq!(sha, before);
    assert_eq!(staging_sha(&fx)?, sha);
    Ok(())
}

#[test]
fn merge_into_a_symbolic_base_leaves_production_and_the_pr_untouched() -> Result<()> {
    let fx = fixture("symbolic-base")?;
    let bare = fx.forge.join("demo.git");
    let main = || git(&bare, &["rev-parse", "refs/heads/main"]);
    let before = main()?;
    let pr = fx.open_pr("feat/1", "staging", "Feature")?;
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

#[cfg(unix)]
#[test]
fn merge_branch_tells_a_hook_rejection_from_a_base_moved_at_receive_time() -> Result<()> {
    let move_base = "unset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES\n\
                     git update-ref refs/heads/staging refs/heads/feat/1 || exit 1\n";
    for (script, moved) in [("echo 'site policy says no' >&2\nexit 1\n", false), (move_base, true)] {
        let fx = fixture("receive-hook")?;
        let before = staging_sha(&fx)?;
        write_script(&fx.forge.join("demo.git/hooks/pre-receive.chained"), script)?;
        let err = merge_feat_err(&fx, &[])?;
        let msg = format!("{err:#}");
        assert_eq!(err.is::<git::BaseMoved>(), moved, "{msg}");
        assert_eq!(msg.contains("moved or was deleted"), moved, "{msg}");
        assert_eq!(msg.contains("site policy says no"), !moved, "{msg}");
        assert_eq!(staging_sha(&fx)?, if moved { head_sha(&fx)? } else { before });
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn merge_branch_keeps_a_base_deleted_or_moved_before_the_push() -> Result<()> {
    for change in ["-d refs/heads/staging", "refs/heads/staging refs/heads/feat/1"] {
        let fx = fixture("base-race")?;
        let wrapper = fx.base.join("change-then-receive");
        let script = format!("git --git-dir=\"$1\" update-ref {change} || exit 1\nexec git-receive-pack \"$@\"\n");
        write_script(&wrapper, &script)?;
        let env = [
            ("GIT_CONFIG_COUNT", std::ffi::OsStr::new("1")),
            ("GIT_CONFIG_KEY_0", std::ffi::OsStr::new("remote...receivepack")),
            ("GIT_CONFIG_VALUE_0", wrapper.as_os_str()),
        ];
        let err = merge_feat_err(&fx, &env)?;
        assert!(err.is::<git::BaseMoved>(), "{err:#}");
        assert!(format!("{err:#}").contains("moved or was deleted"), "{err:#}");
        let expected = if change.starts_with("-d") {
            None
        } else {
            Some(head_sha(&fx)?)
        };
        assert_eq!(staging_sha(&fx).ok(), expected);
    }
    Ok(())
}

#[cfg(unix)]
fn diverge_with_renames_modes_and_union(fx: &Fixture) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let work = &fx.work;
    let write = |file: &str, text: &str| std::fs::write(work.join(file), text);
    let (old, moved) = ("line\n".repeat(20), "other\n".repeat(20));
    git(work, &["checkout", "-q", "staging"])?;
    write(".gitattributes", "NOTES.md merge=union\n")?;
    write("NOTES.md", "notes\n")?;
    write("old.txt", &old)?;
    write("moved.txt", &moved)?;
    commit(work, "run.sh", "seed")?;
    git(work, &["checkout", "-q", "-b", "feat/2"])?;
    git(work, &["mv", "old.txt", "new.txt"])?;
    write("moved.txt", &format!("head\n{moved}"))?;
    write("NOTES.md", "notes\nfrom feature\n")?;
    std::fs::set_permissions(work.join("run.sh"), std::fs::Permissions::from_mode(0o755))?;
    std::os::unix::fs::symlink("new.txt", work.join("link"))?;
    commit(work, "feature.txt", "feature\n\nwhy")?;
    git(work, &["checkout", "-q", "staging"])?;
    git(work, &["mv", "moved.txt", "renamed.txt"])?;
    write("old.txt", &format!("head\n{old}"))?;
    write("NOTES.md", "notes\nfrom staging\n")?;
    commit(work, "staging.txt", "staging")?;
    git(work, &["push", "-q", "origin", "feat/2"])?;
    push_internal(work, "staging")?;
    push_internal(work, "+feat/2:main")
}

#[cfg(unix)]
#[test]
fn merges_match_a_worktree_merge_for_renames_modes_and_attributes() -> Result<()> {
    for (branch, merge) in [("feat/2", "--squash"), ("main", "--no-ff")] {
        let fx = fixture(&format!("parity{merge}"))?;
        diverge_with_renames_modes_and_union(&fx)?;
        let (base, head) = (staging_sha(&fx)?, git(&fx.work, &["rev-parse", "feat/2"])?);
        let (message, who) = ("Title  (#1)\t\n\n\n\nbody \n", CommitIdentity::from_host());
        let sha = git::merge_branch(&fx.forge, "demo", branch, &head, "staging", message, &who, &[])?;

        git(&fx.work, &["merge", "-q", merge, "-m", "reference", "feat/2"])?;
        assert_eq!(show(&fx, "%T", &sha)?, git(&fx.work, &["write-tree"])?);
        let files = git(&fx.work, &["ls-tree", "-r", &sha])?;
        for (mode, file) in [
            ("100755", "\trun.sh"),
            ("120000", "\tlink"),
            ("100644", "\trenamed.txt"),
        ] {
            let found = files.lines().any(|l| l.starts_with(mode) && l.ends_with(file));
            assert!(found, "{mode} {file} missing in {files}");
        }
        let (parents, body) = if merge == "--squash" {
            (base, "Title  (#1)\n\nbody\n\n* feature\n\n  why")
        } else {
            (format!("{base} {head}"), "Title  (#1)\n\nbody")
        };
        assert_eq!(show(&fx, "%P%n%B", &sha)?, format!("{parents}\n{body}"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn merge_branch_signs_when_configured_and_skips_client_push_hooks() -> Result<()> {
    let fx = fixture("signed")?;
    let (bare, signer) = (fx.forge.join("demo.git"), fx.base.join("signer"));
    write_script(
        &signer,
        "cat > /dev/null\nprintf '\\n[GNUPG:] SIG_CREATED \\n' >&2\necho test-signature\n",
    )?;
    for (key, value) in [("commit.gpgSign", "true"), ("gpg.program", &*signer.to_string_lossy())] {
        git(&bare, &["config", key, value])?;
    }
    write_script(&bare.join("hooks/pre-push"), "exit 1\n")?;
    let sha = merge_feat(&fx, &[])?;
    assert!(git(&bare, &["cat-file", "commit", &sha])?.contains("gpgsig test-signature"));
    Ok(())
}

#[test]
fn merge_branch_rejects_a_head_replaced_by_a_tag() -> Result<()> {
    for tag in ["refs/tags/feat/1", "refs/tags/refs/heads/feat/1"] {
        let fx = fixture("head-tag-race")?;
        let bare = fx.forge.join("demo.git");
        let before = staging_sha(&fx)?;
        git(&bare, &["update-ref", tag, "refs/heads/feat/1"])?;
        git(&bare, &["update-ref", "-d", "refs/heads/feat/1"])?;
        let err = merge_feat_err(&fx, &[])?;
        assert!(err.is::<git::HeadChanged>(), "{err:#}");
        assert!(format!("{err:#}").contains("feat/1"), "{err:#}");
        assert_eq!(staging_sha(&fx)?, before);
    }
    Ok(())
}

#[test]
fn a_replace_ref_on_the_head_does_not_change_what_lands() -> Result<()> {
    let fx = fixture("replace-ref")?;
    let bare = fx.forge.join("demo.git");
    let work = fx.work.to_string_lossy();
    let replace_with_evil = |head: &str| -> Result<()> {
        git(&fx.work, &["checkout", "-q", "-B", "evil", &format!("{head}~1")])?;
        commit(&fx.work, "evil.sh", "evil")?;
        git(&bare, &["fetch", "-q", &work, &format!("evil:refs/replace/{head}")])?;
        assert!(git(&bare, &["ls-tree", "--name-only", head])?.contains("evil.sh"));
        Ok(())
    };
    let pr = fx.open_pr("feat/1", "staging", "Feature")?;
    replace_with_evil(&pr.head_sha)?;
    fx.svc.merge_pr("demo", pr.number, false, "test")?;
    assert_eq!(show(&fx, "%T", "origin/staging")?, show(&fx, "%T", &pr.head_sha)?);

    let staged = stage(&fx, "a.txt", "v1")?;
    replace_with_evil(&staged)?;
    promote(&fx, &staged)?;
    Ok(())
}

#[test]
fn staging_to_main_promotion_keeps_full_ancestry() -> Result<()> {
    let fx = fixture("promote")?;
    let feat = fx.open_pr("feat/1", "staging", "Feature")?;
    fx.svc.merge_pr("demo", feat.number, false, "test")?;
    let staging = show(&fx, "%H", "origin/staging")?;
    let main_before = show(&fx, "%H", "origin/main")?;

    let promo = fx.open_pr("staging", "main", "Promote")?;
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
        let paused_fifo = dir.join("paused.fifo");
        let resume_fifo = dir.join("resume.fifo");
        let out = Command::new("mkfifo").args([&paused_fifo, &resume_fifo]).output()?;
        ensure!(
            out.status.success(),
            "mkfifo failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let script = format!(
            "printf '1\\n' > '{}'\ncat '{}' > /dev/null\nexit {exit_code}\n",
            paused_fifo.display(),
            resume_fifo.display(),
        );
        write_script(&bare.join("hooks/pre-receive.chained"), &script)?;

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

#[cfg(unix)]
fn init_feature_repo(svc: &AnvilService, forge: &Path, work: &Path) -> Result<()> {
    init_work_repo(svc, forge, work)?;
    git(work, &["checkout", "-q", "-b", "feat/1"])?;
    commit(work, "b.txt", "add b")?;
    git(work, &["push", "-q", "-u", "origin", "feat/1"])?;
    Ok(())
}

#[cfg(unix)]
type PrResult = Result<anvil_core::model::PullRequest>;

#[cfg(unix)]
fn spawn_merge(forge: &Path, db: &Path, pr: u64) -> std::thread::JoinHandle<PrResult> {
    let (forge, db) = (forge.to_path_buf(), db.to_path_buf());
    std::thread::spawn(move || AnvilService::open(forge, &db)?.merge_pr("demo", pr, false, "merger"))
}

#[cfg(unix)]
fn finish_merge(hook: &mut PauseHook, merge: std::thread::JoinHandle<PrResult>) -> Result<()> {
    hook.resume()?;
    let merged = merge.join().map_err(|_| anyhow::anyhow!("merge thread panicked"))??;
    assert_eq!(merged.state, "merged");
    Ok(())
}

#[cfg(unix)]
fn race_draft_edit(
    hook: &mut PauseHook,
    merge: std::thread::JoinHandle<PrResult>,
    edit: impl FnOnce() -> PrResult + Send + 'static,
) -> Result<(PrResult, PrResult)> {
    use std::time::Duration;

    hook.wait_paused(Duration::from_secs(30))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let edit_thread = std::thread::spawn(move || drop(tx.send(edit())));
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "draft edit returned while merge was still in flight"
    );
    hook.resume()?;

    let merge_res = merge.join().map_err(|_| anyhow::anyhow!("merge thread panicked"))?;
    let edit_res = rx.recv_timeout(Duration::from_secs(30))?;
    edit_thread
        .join()
        .map_err(|_| anyhow::anyhow!("edit thread panicked"))?;
    Ok((merge_res, edit_res))
}

#[cfg(unix)]
fn file_backed_fixture(tag: &str) -> Result<(Fixture, PathBuf)> {
    let base = temp_base(tag);
    let (forge, work, db) = (base.join("forge"), base.join("work"), base.join("anvil.db"));
    let svc = AnvilService::open(forge.clone(), &db)?;
    init_feature_repo(&svc, &forge, &work)?;
    Ok((Fixture { base, forge, work, svc }, db))
}

#[cfg(unix)]
type RaceOutcome = (Fixture, u64, PrResult, PrResult);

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
            let other_forge = fx.base.join("other-forge");
            std::fs::create_dir_all(&other_forge)?;
            git(&other_forge, &["init", "-q", "--bare", "demo.git"])?;
            let db_link = fx.base.join("anvil-link.db");
            std::os::unix::fs::symlink(db, &db_link)?;
            Ok((other_forge, db_link))
        }
        EditHandle::SqliteUri => Ok((
            fx.forge.clone(),
            PathBuf::from(format!("file://{}?mode=rwc", db.display())),
        )),
    }
}

#[cfg(unix)]
fn run_merge_and_draft_race(tag: &str, hook_exit: u8, handle: EditHandle) -> Result<RaceOutcome> {
    let (fx, db) = file_backed_fixture(tag)?;
    let pr = fx.open_pr("feat/1", "staging", "Race test")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, hook_exit)?;

    let merge = spawn_merge(&fx.forge, &db, pr.number);
    let (edit_forge, edit_db) = edit_target(&fx, &db, handle)?;
    let (merge_res, edit_res) = race_draft_edit(&mut hook, merge, move || {
        AnvilService::open(edit_forge, &edit_db)?.update_pr("demo", pr.number, None, None, Some(true), "editor")
    })?;
    Ok((fx, pr.number, merge_res, edit_res))
}

#[cfg(unix)]
fn assert_merge_won_over_draft_edit(
    svc: &AnvilService,
    pr_number: u64,
    merge_res: PrResult,
    edit_res: PrResult,
) -> Result<()> {
    let merged = merge_res?;
    assert_eq!(merged.state, "merged");
    assert!(!merged.draft, "merged PR must not have draft=true");

    let err = edit_res
        .err()
        .context("draft edit unexpectedly succeeded after merge")?;
    assert!(err.to_string().contains("merged"), "{err}");

    let stored = svc.get_pr("demo", pr_number)?;
    assert_eq!(stored.state, "merged");
    assert!(!stored.draft);
    Ok(())
}

#[cfg(unix)]
#[test]
fn draft_edit_waits_for_in_flight_merge_through_every_database_handle() -> Result<()> {
    for (tag, handle) in [
        ("draft-race-merge-wins", EditHandle::SameDb),
        ("draft-race-diff-forge", EditHandle::SeparateForgeSymlink),
        ("draft-race-uri", EditHandle::SqliteUri),
    ] {
        let (fx, pr_number, merge_res, edit_res) = run_merge_and_draft_race(tag, 0, handle)?;
        assert_merge_won_over_draft_edit(&fx.svc, pr_number, merge_res, edit_res)?;
    }
    Ok(())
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
    use std::sync::Arc;

    let fx = Arc::new(fixture("draft-race-memory")?);
    let pr = fx.open_pr("feat/1", "staging", "Mem race")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, 0)?;

    let (merge_fx, edit_fx) = (Arc::clone(&fx), Arc::clone(&fx));
    let merge = std::thread::spawn(move || merge_fx.svc.merge_pr("demo", pr.number, false, "merger"));
    let (merge_res, edit_res) = race_draft_edit(&mut hook, merge, move || {
        edit_fx
            .svc
            .update_pr("demo", pr.number, None, None, Some(true), "editor")
    })?;
    assert_merge_won_over_draft_edit(&fx.svc, pr.number, merge_res, edit_res)
}

#[cfg(unix)]
#[test]
fn shared_memory_uri_serializes_merge_and_draft_edit() -> Result<()> {
    let base = temp_base("shared-mem");
    let uri = PathBuf::from(format!(
        "file:anvil_shared_mem_{}?mode=memory&cache=shared",
        std::process::id()
    ));
    let SeededDb { forge, uri, svc, pr } = seed_repo_at(&base, uri, "Shared mem race")?;
    let mut hook = PauseHook::install(&forge.join("demo.git"), &base, 0)?;
    let merge = spawn_merge(&forge, &uri, pr);
    let (merge_res, edit_res) = race_draft_edit(&mut hook, merge, move || {
        AnvilService::open(forge, &uri)?.update_pr("demo", pr, None, None, Some(true), "editor")
    })?;
    let outcome = assert_merge_won_over_draft_edit(&svc, pr, merge_res, edit_res);
    drop(std::fs::remove_dir_all(&base));
    outcome
}

#[cfg(unix)]
#[test]
fn merge_of_one_pr_does_not_block_editing_another_pr_in_same_repo() -> Result<()> {
    use std::time::Duration;

    let (fx, db) = file_backed_fixture("per-pr-isolation")?;
    let pr1 = fx.open_pr("feat/1", "staging", "PR 1")?;
    let pr2 = fx.open_pr("staging", "staging", "PR 2")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, 0)?;

    let merge_thread = spawn_merge(&fx.forge, &db, pr1.number);
    hook.wait_paused(Duration::from_secs(30))?;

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

    finish_merge(&mut hook, merge_thread)?;
    assert_eq!(fx.svc.get_pr("demo", pr2.number)?.title, "PR 2 updated");
    Ok(())
}

#[cfg(unix)]
fn assert_lock_busy(edit: PrResult) -> Result<()> {
    let err = edit.err().context("contended edit unexpectedly succeeded")?;
    assert!(
        err.is::<anvil_core::PrLockBusyError>(),
        "expected PrLockBusyError: {err:#}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn contended_pr_edit_times_out_for_file_backed_lock() -> Result<()> {
    use std::time::Duration;

    let (fx, db) = file_backed_fixture("file-lock-timeout")?;
    let pr = fx.open_pr("feat/1", "staging", "Timeout test")?;
    let mut hook = PauseHook::install(&fx.forge.join("demo.git"), &fx.base, 0)?;

    let merge_thread = spawn_merge(&fx.forge, &db, pr.number);
    hook.wait_paused(Duration::from_secs(30))?;

    let bounded = AnvilService::open(fx.forge.clone(), &db)?.with_pr_lock_timeout(Duration::from_millis(80));
    assert_lock_busy(bounded.update_pr("demo", pr.number, Some("late"), None, None, "editor"))?;

    finish_merge(&mut hook, merge_thread)
}

#[cfg(unix)]
fn timed_memory_fixture(
    tag: &str,
    timeout: std::time::Duration,
    title: &str,
) -> Result<(std::sync::Arc<Fixture>, u64)> {
    let base = temp_base(tag);
    let (forge, work) = (base.join("forge"), base.join("work"));
    let svc = AnvilService::open_memory(forge.clone())?.with_pr_lock_timeout(timeout);
    init_feature_repo(&svc, &forge, &work)?;
    let fx = std::sync::Arc::new(Fixture { base, forge, work, svc });
    let pr = fx.open_pr("feat/1", "staging", title)?;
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

    let edit = fx.svc.update_pr("demo", pr_num, Some("late"), None, None, "editor");
    assert_lock_busy(edit)?;

    finish_merge(&mut hook, merge_thread)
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
            .with_context(|| format!("expected merge of {repo} #{number} to fail"))?;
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

    let main_pr = fx.open_pr("feat/1", "main", "Main PR")?;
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
    init_feature_repo(&svc, &forge, &work)?;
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

    let same_db = AnvilService::open(db_a.forge.clone(), uri_a_alt)?.with_pr_lock_timeout(timeout);
    assert_lock_busy(same_db.update_pr("demo", db_a.pr, Some("Blocked DB A"), None, None, "editor"))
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
    let merge_thread = spawn_merge(&db_a.forge, &db_a.uri, db_a.pr);
    hook.wait_paused(Duration::from_secs(30))?;

    assert_unrelated_dbs_unblocked_and_same_db_busy(&db_a, &uri_a_alt, &db_b, db_c)?;

    finish_merge(&mut hook, merge_thread)?;
    assert_eq!(db_a.svc.get_pr("demo", db_a.pr)?.state, "merged");
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn approval_pins_both_commits_but_staging_can_advance() -> Result<()> {
    let fx = fixture("guarded")?;
    let svc = &fx.svc;
    let head = stage(&fx, "feature", "Feature")?;
    let base = show(&fx, "%H", "origin/main")?;
    let pr = snapshot_pr(&fx, &head)?;
    let approve = || svc.merge_snapshot("demo", pr.number, &head, &base);
    let unapproved = svc.merge_pr("demo", pr.number, true, "test");
    assert!(unapproved.is_err_and(|e| e.to_string().contains("drover promote demo --prepare")));
    assert!(approve().is_err());
    let record = |time: u64, expected: &str| write_receipt(&fx, &head, expected, time);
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
    stage(&fx, "later", "wait")?;
    assert!(push_internal(&fx.work, "staging:main").is_err());
    approve()?;
    assert_eq!(show(&fx, "%P", "origin/main")?, format!("{base} {head}"));
    assert_eq!(show(&fx, "%T", "origin/main")?, show(&fx, "%T", &head)?);
    Ok(())
}

fn checkout(fx: &Fixture, branch: &str, from: &str) -> Result<String> {
    git(&fx.work, &["fetch", "-q", "origin"])?;
    git(&fx.work, &["checkout", "-q", "-B", branch, &format!("origin/{from}")])
}

fn advance(fx: &Fixture, branch: &str, file: &str, message: &str) -> Result<String> {
    checkout(fx, branch, branch)?;
    commit(&fx.work, file, message)?;
    push_internal(&fx.work, branch)?;
    head_sha(fx)
}

fn stage(fx: &Fixture, file: &str, message: &str) -> Result<String> {
    advance(fx, "staging", file, message)
}

fn sync_main_into_staging(fx: &Fixture) -> Result<String> {
    checkout(fx, "staging", "staging")?;
    git(&fx.work, &["merge", "-q", "-X", "ours", "-m", "sync", "origin/main"])?;
    push_internal(&fx.work, "staging")?;
    head_sha(fx)
}

fn land_tree_on_main(fx: &Fixture, tree_of: &str, message: &str) -> Result<()> {
    let tree = format!("{tree_of}^{{tree}}");
    let sha = git(&fx.work, &["commit-tree", &tree, "-p", "origin/main", "-m", message])?;
    push_internal(&fx.work, &format!("{sha}:refs/heads/main"))
}

fn normal_merge(fx: &Fixture, head: &str) -> Result<String> {
    git(&fx.work, &["merge-tree", "--write-tree", "origin/main", head])
}

fn snapshot_pr(fx: &Fixture, head: &str) -> Result<anvil_core::model::PullRequest> {
    let branch = format!("promotion/{head}");
    git(
        &fx.work,
        &["push", "-q", "origin", &format!("{head}:refs/heads/{branch}")],
    )?;
    std::fs::write(fx.forge.join("demo.git/promotion.json"), policy().to_string())?;
    fx.open_pr(&branch, "main", "Release")
}

fn policy() -> serde_json::Value {
    serde_json::json!({"github":"org/demo","ci":["ci.yml"],"nightly":[]})
}

fn write_receipt(fx: &Fixture, head: &str, base: &str, time: u64) -> Result<()> {
    let receipt = serde_json::json!({
        "repo":"demo","head":head,"base":base,"policy":policy(),"validated_at":time,"runs":{"ci.yml":5}
    });
    Ok(std::fs::write(
        fx.forge.join("demo.git/promotion-ready.json"),
        receipt.to_string(),
    )?)
}

fn promote(fx: &Fixture, head: &str) -> Result<anvil_core::model::PullRequest> {
    let base = show(fx, "%H", "origin/main")?;
    let pr = snapshot_pr(fx, head)?;
    fx.svc.set_check("demo", head, "drover/checks", "pass", "ok", "test")?;
    write_receipt(fx, head, &base, show(fx, "%ct", "origin/staging")?.parse()?)?;
    let merged = fx.svc.merge_snapshot("demo", pr.number, head, &base);
    std::fs::remove_file(fx.forge.join("demo.git/promotion.json"))?;
    if merged.is_ok() {
        assert_eq!(show(fx, "%P", "origin/main")?, format!("{base} {head}"));
        assert_eq!(show(fx, "%T", "origin/main")?, show(fx, "%T", head)?);
    } else {
        assert_eq!(show(fx, "%H", "origin/main")?, base);
    }
    merged
}

fn promote_err(fx: &Fixture, head: &str) -> Result<String> {
    let err = promote(fx, head).err().context("snapshot must be refused")?;
    assert!(!err.is::<git::MergeConflict>(), "{err:#}");
    Ok(format!("{err:#}"))
}

#[test]
fn squashed_promotions_do_not_block_the_next_snapshots() -> Result<()> {
    for (content, conflicts) in [("v3", true), ("base", false)] {
        let fx = fixture(&format!("squashed-{conflicts}"))?;
        for version in ["v1", "v2"] {
            let staged = stage(&fx, "a.txt", version)?;
            land_tree_on_main(&fx, &staged, &format!("release {version}"))?;
        }
        let head = stage(&fx, "a.txt", content)?;
        let normal = normal_merge(&fx, &head).ok();
        assert_eq!(normal.is_none(), conflicts);
        assert_ne!(normal, Some(show(&fx, "%T", &head)?));
        promote(&fx, &head)?;
        assert_eq!(show(&fx, "%an", "origin/main")?, CommitIdentity::from_host().name);

        let next = stage(&fx, "a.txt", "v4")?;
        assert_eq!(normal_merge(&fx, &next)?, show(&fx, "%T", &next)?);
        promote(&fx, &next)?;
    }
    Ok(())
}

#[test]
fn main_only_change_is_refused_by_name_until_staging_merges_it() -> Result<()> {
    let fx = fixture("main-only")?;
    let staged = stage(&fx, "a.txt", "v1")?;
    land_tree_on_main(&fx, &staged, "release v1")?;
    advance(&fx, "main", "hotfix.txt", "urgent hotfix")?;
    let head = stage(&fx, "a.txt", "v2")?;
    let err = promote_err(&fx, &head)?;
    let named = show(&fx, "%h %s", "origin/main")?;
    assert!(err.contains(&named) && !err.contains("release v1"), "{err}");
    assert!(err.contains("Merge `main` into `staging`"), "{err}");

    promote(&fx, &sync_main_into_staging(&fx)?)?;
    assert_eq!(git(&fx.work, &["show", "origin/main:hotfix.txt"])?, "urgent hotfix");
    Ok(())
}

#[test]
fn rollback_on_main_is_not_undone_by_the_next_snapshot() -> Result<()> {
    for squashed in [true, false] {
        let fx = fixture(&format!("rollback-{squashed}"))?;
        for version in ["v1", "v2"] {
            let staged = stage(&fx, "a.txt", version)?;
            if squashed {
                land_tree_on_main(&fx, &staged, &format!("release {version}"))?;
            } else {
                promote(&fx, &staged)?;
            }
        }
        land_tree_on_main(&fx, "origin/main~1", "roll back v2")?;
        let head = stage(&fx, "later.txt", "v3")?;
        assert_eq!(normal_merge(&fx, &head).is_ok(), !squashed);
        let err = promote_err(&fx, &head)?;
        assert!(err.contains("roll back v2") && !err.contains("release v2"), "{err}");
    }
    Ok(())
}

fn assert_undo_after_sync_is_kept(fx: &Fixture) -> Result<()> {
    sync_main_into_staging(fx)?;
    land_tree_on_main(fx, "origin/main~1", "undo on main")?;
    let undone = show(fx, "%T", "origin/main")?;
    let err = promote_err(fx, &stage(fx, "later.txt", "later")?)?;
    assert!(err.contains(&show(fx, "%h %s", "origin/main")?), "{err}");
    assert!(!err.contains("release"), "{err}");

    promote(fx, &sync_main_into_staging(fx)?)?;
    git(&fx.work, &["rm", "-q", "later.txt"])?;
    assert_eq!(git(&fx.work, &["write-tree"])?, undone);
    Ok(())
}

#[test]
fn rollback_after_main_was_merged_into_staging_is_refused() -> Result<()> {
    let fx = fixture("rollback-after-sync")?;
    for version in ["v1", "v2"] {
        let staged = stage(&fx, "a.txt", version)?;
        land_tree_on_main(&fx, &staged, &format!("release {version}"))?;
    }
    assert_undo_after_sync_is_kept(&fx)
}

#[test]
fn hotfix_reverted_after_main_was_merged_into_staging_stays_reverted() -> Result<()> {
    let fx = fixture("hotfix-reverted-after-sync")?;
    let staged = stage(&fx, "a.txt", "v1")?;
    land_tree_on_main(&fx, &staged, "release v1")?;
    advance(&fx, "main", "hotfix.txt", "urgent hotfix")?;
    assert_undo_after_sync_is_kept(&fx)
}

fn assert_undone_work_is_refused(fx: &Fixture, revert: &[&str]) -> Result<()> {
    let landed = show(fx, "%h %s", "HEAD")?;
    git(&fx.work, &[&["revert", "--no-edit"], revert, &["HEAD"]].concat())?;
    push_internal(&fx.work, "main")?;
    let reverted = show(fx, "%h %s", "origin/main")?;
    let head = stage(fx, "a.txt", "v2")?;
    assert_ne!(normal_merge(fx, &head).ok(), Some(show(fx, "%T", &head)?));
    let err = promote_err(fx, &head)?;
    assert!(err.contains(&landed) && err.contains(&reverted), "{err}");
    assert!(
        !err.contains("release v1") && err.contains("revert that work on `staging` too"),
        "{err}"
    );
    Ok(())
}

#[test]
fn feature_reverted_on_main_after_a_squashed_release_stays_reverted() -> Result<()> {
    let fx = fixture("feature-reverted")?;
    let staged = stage(&fx, "a.txt", "v1")?;
    land_tree_on_main(&fx, &staged, "release v1")?;
    stage(&fx, "other.txt", "other")?;
    let feature = stage(&fx, "feature.txt", "risky feature")?;
    checkout(&fx, "main", "main")?;
    git(&fx.work, &["cherry-pick", &feature])?;
    assert_undone_work_is_refused(&fx, &[])
}

fn branch_hotfix(fx: &Fixture) -> Result<()> {
    checkout(fx, "hotfix", "main")?;
    commit(&fx.work, "hotfix.txt", "urgent hotfix")
}

fn merge_hotfix_into_both(fx: &Fixture) -> Result<()> {
    for branch in ["staging", "main"] {
        checkout(fx, branch, branch)?;
        git(&fx.work, &["merge", "-q", "--no-ff", "-m", "merge hotfix", "hotfix"])?;
        push_internal(&fx.work, branch)?;
    }
    Ok(())
}

#[test]
fn hotfix_merged_into_both_branches_then_reverted_on_main_is_refused() -> Result<()> {
    for synced in [false, true] {
        let fx = fixture(&format!("hotfix-both-{synced}"))?;
        if synced {
            let staged = stage(&fx, "a.txt", "v1")?;
            land_tree_on_main(&fx, &staged, "release v1")?;
            sync_main_into_staging(&fx)?;
        }
        branch_hotfix(&fx)?;
        stage(&fx, "other.txt", "other")?;
        merge_hotfix_into_both(&fx)?;
        assert_undone_work_is_refused(&fx, &["-m", "1"])?;
    }
    Ok(())
}

fn assert_only_named(fx: &Fixture, head: &str, commits: &[String]) -> Result<()> {
    let err = promote_err(fx, head)?;
    let named: Vec<&str> = err.lines().filter_map(|line| line.strip_prefix("  ")).collect();
    assert_eq!(named, commits, "{err}");
    Ok(())
}

#[test]
fn only_the_hotfix_is_named_after_several_guarded_promotions() -> Result<()> {
    let fx = fixture("named-after-promotions")?;
    for version in ["v1", "v2", "v1"] {
        promote(&fx, &stage(&fx, "a.txt", version)?)?;
    }
    advance(&fx, "main", "hotfix.txt", "urgent hotfix")?;
    let hotfix = show(&fx, "%h %s", "origin/main")?;
    assert_only_named(&fx, &stage(&fx, "a.txt", "v4")?, &[hotfix])
}

fn assert_reverted_hotfix_is_named(tag: &str, prepare: impl Fn(&Fixture) -> Result<()>, promoted: bool) -> Result<()> {
    let fx = fixture(tag)?;
    branch_hotfix(&fx)?;
    prepare(&fx)?;
    let release = stage(&fx, "other.txt", "other")?;
    merge_hotfix_into_both(&fx)?;
    let mut named = vec![show(&fx, "%h %s", "HEAD")?];
    git(&fx.work, &["revert", "--no-edit", "-m", "1", "HEAD"])?;
    push_internal(&fx.work, "main")?;
    named.push(show(&fx, "%h %s", "origin/main")?);
    if promoted {
        promote(&fx, &release)?;
        advance(&fx, "main", "urgent.txt", "second hotfix")?;
        named.push(show(&fx, "%h %s", "origin/main")?);
    } else if tag == "undo-then-release" {
        land_tree_on_main(&fx, &release, "release other")?;
    }
    assert_only_named(&fx, &stage(&fx, "later.txt", "later")?, &named)
}

#[test]
fn hotfix_reverted_on_main_is_refused_when_staging_repeats_the_earlier_tree() -> Result<()> {
    let repeat_tree = |fx: &Fixture| {
        checkout(fx, "staging", "staging")?;
        git(&fx.work, &["commit", "-q", "--allow-empty", "-m", "empty"])?;
        push_internal(&fx.work, "staging")
    };
    assert_reverted_hotfix_is_named("undo-repeated-tree", repeat_tree, false)
}

#[test]
fn hotfix_reverted_on_main_is_refused_after_a_later_release() -> Result<()> {
    assert_reverted_hotfix_is_named("undo-then-release", |_| Ok(()), false)?;
    assert_reverted_hotfix_is_named("undo-then-promotion", |_| Ok(()), true)
}

#[test]
fn rollback_on_main_is_refused_when_staging_undid_and_restored_the_release() -> Result<()> {
    let fx = fixture("rollback-restored")?;
    for version in ["v1", "v2"] {
        let staged = stage(&fx, "a.txt", version)?;
        land_tree_on_main(&fx, &staged, &format!("release {version}"))?;
    }
    for version in ["v1", "v2"] {
        stage(&fx, "a.txt", version)?;
    }
    land_tree_on_main(&fx, "origin/main~1", "roll back v2")?;
    let rollback = show(&fx, "%h %s", "origin/main")?;
    assert_only_named(&fx, &stage(&fx, "later.txt", "later")?, &[rollback])
}

#[test]
fn hotfix_reverted_on_main_is_refused_when_its_file_has_other_changes() -> Result<()> {
    let fx = fixture("undo-shared-file")?;
    let write = |top: &str, bottom: &str, message: &str| {
        let lines = format!("{top}\n{}{bottom}\n", "same\n".repeat(9));
        std::fs::write(fx.work.join("shared.txt"), lines)?;
        git(&fx.work, &["add", "."])?;
        git(&fx.work, &["commit", "-q", "-m", message])
    };
    checkout(&fx, "staging", "staging")?;
    write("old", "old", "shared")?;
    push_internal(&fx.work, "staging")?;
    land_tree_on_main(&fx, "staging", "release shared")?;
    sync_main_into_staging(&fx)?;
    checkout(&fx, "hotfix", "main")?;
    write("urgent", "old", "urgent hotfix")?;
    checkout(&fx, "staging", "staging")?;
    write("old", "new", "other change")?;
    push_internal(&fx.work, "staging")?;
    stage(&fx, "third.txt", "third")?;
    merge_hotfix_into_both(&fx)?;
    git(&fx.work, &["cherry-pick", "staging~2"])?;
    git(&fx.work, &["revert", "--no-edit", "-m", "1", "HEAD~1"])?;
    push_internal(&fx.work, "main")?;
    let named = git(
        &fx.work,
        &["log", "--first-parent", "--reverse", "-3", "--format=%h %s"],
    )?;
    let named: Vec<String> = named.lines().map(str::to_owned).collect();
    assert_only_named(&fx, &stage(&fx, "later.txt", "later")?, &named)
}
