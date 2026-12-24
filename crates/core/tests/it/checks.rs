use super::fixture::Fixture;
use super::support::git;
use anvil_core::browse::BrowseError;
use anyhow::Result;

fn is_not_found<T>(result: Result<T>) -> bool {
    result.is_err_and(|e| matches!(e.downcast_ref(), Some(BrowseError::NotFound(_))))
}

#[test]
fn a_ref_named_like_a_sha_or_a_non_commit_object_never_receives_a_check() -> Result<()> {
    let fx = Fixture::new("check-id")?;
    let bare = fx.forge.join("demo.git");
    git(&fx.work, &["tag", "-am", "v1", "v1", "feat/1"])?;
    git(&fx.work, &["push", "-q", "origin", "v1"])?;
    let id = |spec: &str| git(&bare, &["rev-parse", spec]);
    let (head, other) = (id("feat/1")?, id("feat/2")?);
    let short: String = head.chars().take(10).collect();
    let refused = [short.clone(), id("v1")?, id("feat/1^{tree}")?, id("feat/1:b.txt")?];
    git(&bare, &["update-ref", &format!("refs/heads/{short}"), &other])?;
    for sha in refused {
        assert!(
            is_not_found(fx.svc.set_check("demo", &sha, "ci", "pass", "", "test")),
            "{sha}"
        );
    }
    assert_eq!(fx.svc.list_checks("demo", &head)?.len(), 0);
    assert_eq!(fx.svc.list_checks("demo", &other)?.len(), 0);
    Ok(())
}

#[test]
fn checks_of_a_pruned_commit_stay_listed_by_full_sha() -> Result<()> {
    let fx = Fixture::new("check-pruned")?;
    let bare = fx.forge.join("demo.git");
    let gone = git(&bare, &["rev-parse", "feat/1"])?;
    fx.svc.set_check("demo", &gone, "ci", "pass", "", "test")?;
    git(&bare, &["update-ref", "-d", "refs/heads/feat/1"])?;
    git(&bare, &["prune", "--expire=now"])?;
    assert!(is_not_found(fx.svc.set_check("demo", &gone, "ci", "fail", "", "test")));
    assert_eq!(fx.svc.list_checks("demo", &gone.to_uppercase())?.len(), 1);
    Ok(())
}
