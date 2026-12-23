use anyhow::{ensure, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("anvil-cli-{name}-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

pub fn stdout(what: &str, out: &Output) -> Result<String> {
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{what} failed: {err}");
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let identity = ["-c", "user.name=Test", "-c", "user.email=test@local"];
    let out = Command::new("git")
        .current_dir(dir)
        .args(identity)
        .args(args)
        .output()?;
    Ok(stdout(&format!("git {}", args.join(" ")), &out)?.trim().to_owned())
}

pub fn write_script(path: &Path, text: &str) -> Result<()> {
    fs::write(path, text)?;
    Ok(fs::set_permissions(path, fs::Permissions::from_mode(0o755))?)
}

pub fn run_script(dir: &Path, script: &str, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    let path = format!("{}:{}", dir.display(), std::env::var("PATH")?);
    let mut cmd = Command::new("sh");
    cmd.current_dir(dir).args(["-c", script, "script.sh"]).args(args);
    Ok(cmd.env("PATH", path).envs(env.iter().copied()).output()?)
}
