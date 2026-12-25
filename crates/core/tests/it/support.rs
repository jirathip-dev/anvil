use anyhow::{ensure, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Run `git args` in `dir`, failing with its stderr; returns trimmed stdout.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").current_dir(dir).args(args).output()?;
    ensure!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Create `work` as a repo on `branch` with a test identity and `origin` as its remote.
pub fn init_work(work: &Path, branch: &str, origin: &str) -> Result<()> {
    std::fs::create_dir_all(work)?;
    for args in [
        &["init", "-q", "-b", branch][..],
        &["config", "user.name", "Agent"],
        &["config", "user.email", "agent@local"],
        &["remote", "add", "origin", origin],
    ] {
        git(work, args)?;
    }
    Ok(())
}

/// Commit `content` to `file` in `work`, with the content as the message; returns the new HEAD.
pub fn commit(work: &Path, file: &str, content: &str) -> Result<String> {
    std::fs::write(work.join(file), content)?;
    git(work, &["add", "-A"])?;
    git(work, &["commit", "-qm", content])?;
    git(work, &["rev-parse", "HEAD"])
}

/// A temp path for one test, removed with everything under it on drop.
pub struct TempBase(PathBuf);

impl std::ops::Deref for TempBase {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempBase {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// A fresh temp path for one test, unique across calls and processes; the caller creates it.
pub fn temp_base(tag: &str) -> TempBase {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("anvil-core-{tag}-{}-{n}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    TempBase(base)
}
