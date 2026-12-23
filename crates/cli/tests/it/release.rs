use crate::support::{git, stdout, write_script, TempDir};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const SCRIPT: &str = include_str!("../../../../scripts/release.sh");

const CHANGELOG: &str = "# Changelog\n\n## [Unreleased]\n\n- Not yet.\n\n## [0.2.0] - 2026-01-02\n\n### Added\n\n\
    - Second.\n\n## [0.1.0]\n\n- First.\n\n[0.1.0]: https://example.com/v0.1.0\n";

const FAKE_GH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> gh.log
case "$1 $2" in
  "release view") exit 1 ;;
  "api --paginate") cat published ;;
esac
"#;

struct Fixture(TempDir);

fn ok(out: &Output) -> Result<String> {
    stdout("release.sh", out)
}

fn refusal(out: &Output) -> Result<String> {
    ensure!(!out.status.success() && out.stdout.is_empty(), "expected a refusal");
    Ok(String::from_utf8_lossy(&out.stderr).into_owned())
}

impl Fixture {
    fn new(name: &str) -> Result<Self> {
        let fx = Self(TempDir::new(&format!("release-{name}"))?);
        fs::create_dir_all(fx.path("dist"))?;
        write_script(&fx.path("release.sh"), SCRIPT)?;
        write_script(&fx.path("gh"), FAKE_GH)?;
        fs::write(fx.path("dist/anvil-test-target"), "binary")?;
        fs::write(fx.path("CHANGELOG.md"), CHANGELOG)?;
        fx.git(&["init", "-q", "-b", "main"])?;
        fx.commit("0.2.0")?;
        fx.git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        Ok(fx)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0 .0.join(name)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        git(&self.0 .0, args)
    }

    fn commit(&self, version: &str) -> Result<()> {
        let toml = format!("[workspace.package]\nversion = \"{version}\"\n\n[other]\nversion = \"9.9.9\"\n");
        fs::write(self.path("Cargo.toml"), toml)?;
        self.git(&["add", "Cargo.toml"])?;
        self.git(&["commit", "-q", "--allow-empty", "-m", version]).map(drop)
    }

    fn release(&self, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
        let path = format!("{}:{}", self.0 .0.display(), std::env::var("PATH")?);
        let mut cmd = Command::new("sh");
        cmd.current_dir(&self.0 .0).arg("release.sh").args(args);
        Ok(cmd.env("PATH", path).envs(env.iter().copied()).output()?)
    }

    fn meta(&self, ref_type: &str, ref_name: &str) -> Result<Output> {
        self.release(&["meta"], &[("REF_TYPE", ref_type), ("REF_NAME", ref_name)])
    }

    fn publish(&self, tag: &str, prerelease: &str, published: &str) -> Result<String> {
        fs::write(self.path("published"), published)?;
        fs::write(self.path("gh.log"), "")?;
        let env = [
            ("TAG", tag),
            ("PRERELEASE", prerelease),
            ("REPO", "o/r"),
            ("SHA", "abc"),
        ];
        ok(&self.release(&["publish"], &env)?)?;
        Ok(fs::read_to_string(self.path("gh.log"))?)
    }
}

#[test]
fn branches_keep_their_build_names() -> Result<()> {
    let fx = Fixture::new("branches")?;
    let sha = fx.git(&["rev-parse", "HEAD"])?;
    let sha7 = sha.get(..7).context("short sha")?;
    for (branch, tag, prerelease) in [("main", "build-", false), ("staging", "build-staging-", true)] {
        let want = format!("tag={tag}{sha7}\nsha={sha}\nprerelease={prerelease}\n");
        assert_eq!(ok(&fx.meta("branch", branch)?)?, want);
    }
    assert!(refusal(&fx.meta("branch", "v0.2.0")?)?.contains("releases come from"));
    Ok(())
}

#[test]
fn a_milestone_tag_must_be_on_main_and_match_the_crate_and_changelog() -> Result<()> {
    let fx = Fixture::new("milestone")?;
    let sha = fx.git(&["rev-parse", "HEAD"])?;
    let want = format!("tag=v0.2.0\nsha={sha}\nprerelease=false\n");
    assert_eq!(ok(&fx.meta("tag", "v0.2.0")?)?, want);
    for bad in ["v1.0.0", "v0.2", "v0.2.0-rc.1", "v0.02.0", "vnext"] {
        assert!(refusal(&fx.meta("tag", bad)?)?.contains("is not a v0.x.y tag"), "{bad}");
    }
    assert!(refusal(&fx.meta("tag", "v0.1.0")?)?.contains("the crate version is 0.2.0"));
    fx.commit("0.3.0")?;
    assert!(refusal(&fx.meta("tag", "v0.3.0")?)?.contains("is not on main"));
    fx.git(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    assert!(refusal(&fx.meta("tag", "v0.3.0")?)?.contains("no notes under '## [0.3.0]'"));
    Ok(())
}

#[test]
fn notes_are_only_that_versions_section() -> Result<()> {
    let fx = Fixture::new("notes")?;
    assert_eq!(ok(&fx.release(&["notes", "0.2.0"], &[])?)?, "### Added\n\n- Second.\n");
    assert_eq!(ok(&fx.release(&["notes", "0.1.0"], &[])?)?, "- First.\n");
    fs::write(fx.path("CHANGELOG.md"), "## [0.2.0]\n\n## [0.1.0]\n\n- First.\n")?;
    assert!(refusal(&fx.release(&["notes", "0.2.0"], &[])?)?.contains("no notes"));
    Ok(())
}

#[test]
fn the_newest_milestone_is_latest_and_builds_leave_it_there() -> Result<()> {
    let fx = Fixture::new("latest")?;
    for (tag, published, latest) in [
        ("build-abc1234", "build-abc1234\nbuild-1111111\n", "build-abc1234"),
        ("build-abc1234", "build-abc1234\nv0.9.0\nv0.10.0\nv1.0.0\n", "v0.10.0"),
        ("v0.2.0", "build-1111111\nv0.1.0\n", "v0.2.0"),
        ("v0.2.0", "v0.3.0\nv0.2.0\n", "v0.3.0"),
    ] {
        let log = fx.publish(tag, "false", published)?;
        assert!(
            log.contains("--clobber dist/anvil-test-target dist/SHA256SUMS\n"),
            "{log}"
        );
        assert!(log.contains(" --latest=false\n"), "{log}");
        assert!(
            log.ends_with(&format!("release edit {latest} -R o/r --latest\n")),
            "{log}"
        );
        assert_eq!(log.contains("--notes ### Added\n\n- Second."), tag == "v0.2.0", "{log}");
    }
    let log = fx.publish("build-staging-abc1234", "true", "v0.2.0\n")?;
    assert!(log.ends_with(" --prerelease\n") && !log.contains("--latest"), "{log}");
    Ok(())
}
