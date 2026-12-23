use super::support::init_work;
use anvil_core::model::PullRequest;
use anvil_core::AnvilService;
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A forge with a `demo` repo and a clone of it, removed on drop.
pub struct Fixture {
    pub base: PathBuf,
    pub forge: PathBuf,
    pub work: PathBuf,
    pub svc: AnvilService,
}

impl Fixture {
    /// Open a ready pull request on `demo`.
    pub fn open_pr(&self, head: &str, base: &str, title: &str) -> Result<PullRequest> {
        self.svc.create_pr("demo", None, head, base, title, "", false, "test")
    }

    /// Merge `repo`'s pull request `number`, returning the error it must fail with.
    pub fn merge_err(&self, repo: &str, number: u64, allow_main: bool) -> Result<anyhow::Error> {
        let err = self.svc.merge_pr(repo, number, allow_main, "test").err();
        err.with_context(|| format!("merge of {repo} #{number} must fail"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.base));
    }
}

/// Create the `demo` forge repo and an empty `staging` clone of it in `work`.
pub fn init_work_repo(svc: &AnvilService, forge: &Path, work: &Path) -> Result<()> {
    svc.create_repo("demo", "staging", "test")?;
    let origin = forge.join("demo.git").to_string_lossy().into_owned();
    init_work(work, "staging", &origin)
}

/// Push from `work` with `env` as the only Anvil variables set.
pub fn push_env(work: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(work)
        .env_remove("ANVIL_INTERNAL_MERGE")
        .env_remove("ANVIL_OWNER_TOKEN")
        .arg("push")
        .args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    Ok(cmd.output()?)
}

/// Like [`push_env`], failing with its stderr when the push is refused.
pub fn push_with(work: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<()> {
    let out = push_env(work, args, env)?;
    ensure!(
        out.status.success(),
        "push {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
