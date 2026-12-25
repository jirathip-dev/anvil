use super::support::{commit, git, init_work, temp_base};
use anvil_core::browse::{list_branches, Branch};
use anyhow::{ensure, Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const TRACED_ROOT: &str = "ANVIL_TEST_TRACED_ROOT";

fn list(origin: &Path, old_git: bool) -> Result<(Vec<Branch>, String)> {
    let root = origin.parent().context("forge dir")?;
    fs::write(root.join("old"), if old_git { "old" } else { "" })?;
    fs::write(root.join("log"), "")?;
    Ok((list_branches(root, "demo")?, fs::read_to_string(root.join("log"))?))
}

fn traced(test: &str, body: fn(&Path, &Path) -> Result<()>) -> Result<()> {
    if let Some(root) = std::env::var_os(TRACED_ROOT) {
        let (work, origin) = (Path::new(&root).join("work"), Path::new(&root).join("demo.git"));
        git(Path::new(&root), &["init", "-q", "--bare", "-b", "main", "demo.git"])?;
        init_work(&work, "main", &origin.to_string_lossy())?;
        commit(&work, "a", "root")?;
        commit(&work, "a", "second")?;
        return body(&work, &origin);
    }
    let (root, path) = (temp_base("branches"), std::env::var("PATH")?);
    let git = root.join("bin/git");
    fs::create_dir_all(root.join("bin"))?;
    let script = format!(
        "#!/bin/sh\nPATH='{path}'\ncase \"$*\" in *'{root}/demo.git'*) echo \"$*\" >>'{root}/log' ;; esac\n\
         case \"$*\" in *ahead-behind*) [ ! -s '{root}/old' ] || exit 128 ;; esac\nexec git \"$@\"\n",
        root = root.display(),
    );
    fs::write(&git, script)?;
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755))?;
    let child = Command::new(std::env::current_exe()?)
        .args(["--exact", &format!("branches::{test}")])
        .env("PATH", format!("{}/bin:{path}", root.display()))
        .env(TRACED_ROOT, &*root)
        .output()?;
    let passed = child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed");
    ensure!(passed, "{test} in a child process: {child:?}");
    Ok(())
}

#[test]
fn one_git_command_counts_the_same_as_one_per_branch() -> Result<()> {
    traced("one_git_command_counts_the_same_as_one_per_branch", |work, origin| {
        git(work, &["branch", "equal"])?;
        git(work, &["branch", "behind", "HEAD~1"])?;
        git(work, &["checkout", "-q", "-b", "ahead"])?;
        commit(work, "b", "ahead one")?;
        commit(work, "b", "ahead two")?;
        git(work, &["checkout", "-q", "-b", "diverged", "behind"])?;
        commit(work, "c", "diverged")?;
        git(work, &["checkout", "-q", "--orphan", "unrelated"])?;
        commit(work, "d", "unrelated")?;
        git(work, &["push", "-q", "origin", "--all"])?;
        git(origin, &["tag", "main", "unrelated"])?;
        git(origin, &["tag", "ahead", "behind"])?;

        let (branches, calls) = list(origin, false)?;
        let count = |b: &Branch| format!("{} +{} -{}", b.name, b.ahead, b.behind);
        let mut counts: Vec<_> = branches.iter().map(count).collect();
        counts.sort_unstable();
        let expected = "ahead +2 -0, behind +0 -1, diverged +1 -1, equal +0 -0, main +0 -0, unrelated +1 -2";
        assert_eq!(counts.join(", "), expected);
        assert_eq!(calls.matches(" rev-list ").count(), 0, "{calls:?}");
        let (fallback, calls) = list(origin, true)?;
        assert_eq!(fallback, branches);
        assert_eq!(calls.matches(" rev-list ").count(), 5, "{calls:?}");
        Ok(())
    })
}

#[test]
fn a_hundred_branches_run_no_more_git_than_one() -> Result<()> {
    traced("a_hundred_branches_run_no_more_git_than_one", |work, origin| {
        git(work, &["push", "-q", "origin", "main"])?;
        let (one, for_one) = list(origin, false)?;
        let specs: Vec<String> = (1..100).map(|n| format!("main:refs/heads/b{n}")).collect();
        let specs: Vec<&str> = specs.iter().map(String::as_str).collect();
        git(work, &[&["push", "-q", "origin"], &specs[..]].concat())?;
        let (hundred, for_hundred) = list(origin, false)?;
        assert_eq!((one.len(), hundred.len(), for_one.is_empty()), (1, 100, false));
        assert_eq!(for_hundred, for_one);
        Ok(())
    })
}
