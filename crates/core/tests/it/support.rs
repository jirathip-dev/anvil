//! Helpers shared by the integration tests.

use anyhow::{ensure, Result};
use std::path::Path;
use std::process::Command;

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
