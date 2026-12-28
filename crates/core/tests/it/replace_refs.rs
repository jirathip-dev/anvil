use super::fixture::{push_env, Fixture};
use super::protection::{assert_rejected, commit, fixture, push};
use super::support::git;
use anvil_core::{browse, git as forge_git, search};
use anyhow::{ensure, Result};

struct Swapped {
    fx: Fixture,
    real: String,
    benign: String,
}

impl Swapped {
    fn new(tag: &str) -> Result<Self> {
        let fx = fixture(tag)?;
        let parent = git(&fx.work, &["rev-parse", "HEAD"])?;
        let token = format!("{}a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8", concat!("gh", "p_"));
        std::fs::write(fx.work.join("payload.txt"), format!("{token}\n"))?;
        let real = commit(&fx.work, "real\n\nCo-Authored-By: Claude <noreply@anthropic.com>")?;
        push(&fx.work, &["origin", "feat/1"])?;
        git(&fx.work, &["checkout", "-q", "-b", "benign", &parent])?;
        std::fs::write(fx.work.join("readme"), "harmless\n")?;
        let benign = commit(&fx.work, "benign")?;
        Ok(Self { fx, real, benign })
    }

    fn bare(&self, args: &[&str]) -> Result<String> {
        git(&self.fx.forge.join("demo.git"), args)
    }

    fn plant(&self) -> Result<()> {
        push(&self.fx.work, &["origin", "benign"])?;
        self.bare(&["update-ref", &format!("refs/replace/{}", self.real), &self.benign])?;
        let swapped = self.bare(&["ls-tree", "--name-only", &self.real])?;
        ensure!(
            swapped.contains("readme") && !swapped.contains("payload.txt"),
            "plain git should honour the planted replace ref: {swapped}"
        );
        Ok(())
    }
}

#[test]
fn bug_108_only_branches_and_tags_can_be_pushed_and_other_refs_only_deleted() -> Result<()> {
    let s = Swapped::new("replace-push")?;
    let work = &s.fx.work;
    let replace = format!("refs/replace/{}", s.real);
    let spec = format!("{}:{replace}", s.benign);
    let token = s.fx.svc.rotate_owner_token("demo", "test")?;
    let bypass = [("ANVIL_INTERNAL_MERGE", "1"), ("ANVIL_OWNER_TOKEN", token.as_str())];
    for env in [&[][..], &bypass] {
        assert_rejected(&push_env(work, &["origin", &spec], env)?, "only branches and tags");
    }
    for name in ["refs/Replace/x", "refs/notes/commits", "refs/pull/1/head"] {
        let out = push_env(work, &["origin", &format!("{}:{name}", s.benign)], &[])?;
        assert_rejected(&out, "only branches and tags");
    }
    let stored = s.bare(&["for-each-ref", "refs/replace", "refs/notes", "refs/pull"])?;
    assert_eq!(stored, "");

    s.plant()?;
    let update = push_env(work, &["origin", &format!("+HEAD~1:{replace}")], &[])?;
    assert_rejected(&update, "only branches and tags");
    push(work, &["origin", &format!(":{replace}")])?;
    assert_eq!(s.bare(&["for-each-ref", "refs/replace"])?, "");

    push(work, &["origin", "HEAD:refs/tags/v1"])?;
    push(work, &["origin", ":refs/tags/v1"])?;

    s.bare(&["update-ref", "refs/Heads/other", &s.benign])?;
    for spec in [":refs/Heads/other", "HEAD:refs/HEADS/new"] {
        assert_rejected(&push_env(work, &["origin", spec], &[])?, "differs only by case");
    }
    Ok(())
}

#[test]
fn bug_108_a_stored_replace_ref_does_not_change_what_review_and_browse_show() -> Result<()> {
    let s = Swapped::new("replace-read")?;
    s.plant()?;
    let forge = &s.fx.forge;
    let found = search::search_repo(forge, "demo", "a1B2c3D4", Some("feat/1"), None)?;
    for text in [
        forge_git::pr_diff(forge, "demo", "staging", "feat/1")?,
        format!("{:?}", browse::commit(forge, "demo", &s.real)?),
        format!("{:?}", browse::compare(forge, "demo", "staging...feat/1", 10)?),
        format!("{:?}", browse::tree(forge, "demo", "feat/1")?),
        format!("{:?}", browse::blob(forge, "demo", "feat/1/payload.txt")?),
        format!("{found:?}"),
    ] {
        assert!(text.contains("payload.txt") && !text.contains("harmless"), "{text}");
    }
    Ok(())
}

#[test]
fn bug_108_a_stored_replace_ref_cannot_get_a_secret_past_the_mirror_scan() -> Result<()> {
    let s = Swapped::new("replace-mirror")?;
    s.plant()?;
    let remote = s.fx.base.join("remote.git");
    let url = remote.to_string_lossy().into_owned();
    git(&s.fx.base, &["init", "-q", "--bare", &url])?;
    let refused = s.fx.svc.mirror_push("demo", &url, "feat/1", true, "test");
    assert!(refused.is_err_and(|e| e
        .to_string()
        .contains("github-classic-token in refs/heads/feat/1:payload.txt")));
    assert_eq!(git(&remote, &["for-each-ref"])?, "");
    Ok(())
}

#[test]
fn a_stored_replace_ref_cannot_hide_an_ai_trailer() -> Result<()> {
    let s = Swapped::new("replace-trailer")?;
    let pr = s.fx.open_pr("feat/1", "staging", "feat")?;
    s.plant()?;
    s.fx.svc.set_protection("demo", None, None, Some(true), "test")?;
    let merged = s.fx.svc.merge_pr("demo", pr.number, false, "test");
    assert!(merged.is_err_and(|e| e.to_string().contains("AI Co-Authored-By")));

    s.bare(&["update-ref", "-d", "refs/heads/feat/1"])?;
    let out = push_env(&s.fx.work, &["origin", &format!("{}:refs/heads/feat/2", s.real)], &[])?;
    assert_rejected(&out, "AI Co-Authored-By");
    Ok(())
}
