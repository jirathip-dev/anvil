use crate::model::{FailingPr, ImportPr, ImportRequest};
use crate::test_support::{commit, git, init_work, temp_base, TempBase};
use crate::AnvilService;
use anyhow::Result;
use serde_json::json;
use std::path::Path;

fn forge(tag: &str, repos: &[&str]) -> Result<(TempBase, AnvilService)> {
    let base = temp_base(tag);
    let svc = AnvilService::open_memory(base.join("forge"))?;
    for repo in repos {
        svc.create_repo(repo, "staging", "test")?;
        let origin = base.join(format!("forge/{repo}.git"));
        init_work(&base.join(repo), "staging", &origin.to_string_lossy())?;
        push(&base, repo, "staging", "base\n")?;
    }
    Ok((base, svc))
}

fn push(base: &Path, repo: &str, branch: &str, content: &str) -> Result<String> {
    let work = base.join(repo);
    git(&work, &["checkout", "-q", "-B", branch])?;
    let sha = commit(&work, "a.txt", content)?;
    git(&work, &["push", "-q", "origin", branch])?;
    Ok(sha)
}

fn open_pr(svc: &AnvilService, repo: &str, branch: &str, draft: bool) -> Result<u64> {
    let pr = svc.create_pr(repo, None, branch, "staging", branch, "", draft, "test")?;
    Ok(pr.number)
}

fn check(svc: &AnvilService, repo: &str, sha: &str, state: &str) -> Result<()> {
    svc.set_check(repo, sha, "ci", state, "", "test").map(drop)
}

fn keys(prs: &[FailingPr]) -> Vec<(&str, u64)> {
    prs.iter().map(|pr| (pr.repo.as_str(), pr.number)).collect()
}

fn assert_fails(svc: &AnvilService, want: &str) {
    let got = svc
        .failing_prs()
        .map_or_else(|err| format!("{err:#}"), |prs| format!("listed {prs:?}"));
    assert!(got.contains(want), "{got}");
}

#[test]
fn only_a_failure_on_the_live_head_counts() -> Result<()> {
    let (base, svc) = forge("failing-head", &["demo"])?;
    let first = push(&base, "demo", "feat", "v1\n")?;
    let number = open_pr(&svc, "demo", "feat", false)?;
    check(&svc, "demo", &first, "fail")?;
    assert_eq!(keys(&svc.failing_prs()?), [("demo", number)]);

    let second = push(&base, "demo", "feat", "v2\n")?;
    assert_eq!(keys(&svc.failing_prs()?), []);
    check(&svc, "demo", &second, "pass")?;
    assert_eq!(keys(&svc.failing_prs()?), []);

    let third = push(&base, "demo", "feat", "v3\n")?;
    check(&svc, "demo", &third, "fail")?;
    let listed = svc.failing_prs()?;
    assert_eq!(
        listed.first().map(|pr| (pr.head_sha.as_str(), pr.failed_checks)),
        Some((third.as_str(), 1))
    );
    check(&svc, "demo", &third, "pass")?;
    assert_eq!(keys(&svc.failing_prs()?), []);
    Ok(())
}

#[test]
fn drafts_and_closed_prs_are_not_listed() -> Result<()> {
    let (base, svc) = forge("failing-state", &["demo"])?;
    let mut numbers = Vec::new();
    for (branch, draft) in [("ready", false), ("draft", true), ("closed", false)] {
        let sha = push(&base, "demo", branch, branch)?;
        numbers.push(open_pr(&svc, "demo", branch, draft)?);
        check(&svc, "demo", &sha, "fail")?;
    }
    let [ready, draft, closed] = numbers[..] else {
        anyhow::bail!("want three PRs, got {numbers:?}");
    };
    svc.update_pr("demo", closed, None, None, None, Some("closed"), "test")?;
    assert_eq!(keys(&svc.failing_prs()?), [("demo", ready)]);

    svc.update_pr("demo", ready, None, None, Some(true), None, "test")?;
    svc.update_pr("demo", draft, None, None, Some(false), None, "test")?;
    assert_eq!(keys(&svc.failing_prs()?), [("demo", draft)]);
    Ok(())
}

#[test]
fn repos_share_one_answer_newest_first() -> Result<()> {
    let (base, svc) = forge("failing-order", &["alpha", "beta"])?;
    for (repo, number, updated_at) in [("alpha", 1, 100), ("alpha", 2, 300), ("beta", 1, 200), ("beta", 2, 300)] {
        let branch = format!("feat/{number}");
        let sha = push(&base, repo, &branch, &format!("{repo} {number}\n"))?;
        let pr: ImportPr = serde_json::from_value(json!({
            "number": number, "title": branch, "head_branch": branch, "base_branch": "staging",
            "created_at": 1, "updated_at": updated_at,
        }))?;
        let req = ImportRequest {
            issues: Vec::new(),
            prs: vec![pr],
            skip_existing: false,
        };
        svc.import_history(repo, req, "test")?;
        check(&svc, repo, &sha, "fail")?;
    }
    assert_eq!(
        keys(&svc.failing_prs()?),
        [("alpha", 2), ("beta", 2), ("beta", 1), ("alpha", 1)]
    );
    Ok(())
}

#[test]
fn an_unreadable_repo_or_branch_fails_by_name() -> Result<()> {
    let (base, svc) = forge("failing-unreadable", &["alpha", "beta"])?;
    for repo in ["alpha", "beta"] {
        let sha = push(&base, repo, "feat", repo)?;
        open_pr(&svc, repo, "feat", false)?;
        check(&svc, repo, &sha, "fail")?;
    }
    let repo_dir = base.join("forge/beta.git");
    let (head, loose, packed) = (
        repo_dir.join("HEAD"),
        repo_dir.join("refs/heads/feat"),
        repo_dir.join("packed-refs"),
    );

    std::fs::rename(&head, repo_dir.join("HEAD.bak"))?;
    assert_fails(&svc, "repo `beta`: reading HEAD");
    std::fs::rename(repo_dir.join("HEAD.bak"), &head)?;

    let sha = std::fs::read(&loose)?;
    std::fs::write(&loose, "")?;
    assert_fails(&svc, "repo `beta`: branch `feat`");

    std::fs::remove_file(&loose)?;
    std::fs::create_dir(&packed)?;
    assert_fails(&svc, "repo `beta`: reading packed-refs");
    std::fs::remove_dir(&packed)?;
    std::fs::write(&loose, sha)?;
    assert_eq!(svc.failing_prs()?.len(), 2);

    std::fs::rename(&repo_dir, base.join("gone.git"))?;
    assert_fails(&svc, "repo `beta`: repo `beta` not found");
    Ok(())
}

#[test]
fn a_pr_whose_branch_is_deleted_keeps_its_last_head() -> Result<()> {
    let (base, svc) = forge("failing-deleted", &["demo"])?;
    let sha = push(&base, "demo", "feat", "v1\n")?;
    let number = open_pr(&svc, "demo", "feat", false)?;
    check(&svc, "demo", &sha, "fail")?;
    git(&base.join("demo"), &["push", "-q", "origin", ":feat"])?;
    assert_eq!(keys(&svc.failing_prs()?), [("demo", number)]);
    Ok(())
}
