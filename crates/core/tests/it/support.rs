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

/// A fresh temp path for one test, unique across calls and processes; the caller creates and removes it.
pub fn temp_base(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("anvil-core-{tag}-{}-{n}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    base
}
