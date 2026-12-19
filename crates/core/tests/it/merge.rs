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

/// A `demo` repo with `staging` and `main` seeded, and a three-commit `feat/1` pushed and checked out in `work`.
fn fixture(tag: &str) -> Result<Fixture> {
    let base = std::env::temp_dir().join(format!("anvil-merge-{tag}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    let (forge, work) = (base.join("forge"), base.join("work"));
    let svc = AnvilService::open_memory(forge.clone())?;
    svc.create_repo("demo", "staging", "test")?;
    std::fs::create_dir_all(&work)?;
    let origin = forge.join("demo.git").to_string_lossy().into_owned();
    for args in [
        &["init", "-q", "-b", "staging"][..],
        &["config", "user.name", "Agent"],
        &["config", "user.email", "agent@local"],
        &["remote", "add", "origin", &origin],
    ] {
        git(&work, args)?;
    }
    commit(&work, "a.txt", "base")?;
    git(&work, &["push", "-q", "origin", "staging"])?;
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
        .create_pr("demo", None, "feat/1", "staging", "Unlinked", "", "test")?;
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
    let sha = git::merge_branch(&fx.forge, "demo", "feat/1", &head, "staging", "Squash (#1)", &who)?;
    assert_eq!(
        show(&fx, "%H %an <%ae> %cn <%ce>", "origin/staging")?,
        format!("{sha} Host Owner <owner@example.com> Host Owner <owner@example.com>")
    );
    Ok(())
}

#[test]
fn staging_to_main_promotion_keeps_full_ancestry() -> Result<()> {
    let fx = fixture("promote")?;
    let feat = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "Feature", "", "test")?;
    fx.svc.merge_pr("demo", feat.number, false, "test")?;
    let staging = show(&fx, "%H", "origin/staging")?;
    let main_before = show(&fx, "%H", "origin/main")?;

    let promo = fx
        .svc
        .create_pr("demo", None, "staging", "main", "Promote", "", "test")?;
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
