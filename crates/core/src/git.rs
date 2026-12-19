use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn validate_repo_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 100 {
        bail!("invalid repo name `{name}`");
    }
    if name.starts_with('.') || name.contains("..") {
        bail!("invalid repo name `{name}`");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("repo name `{name}` contains invalid characters");
    }
    Ok(())
}

pub fn bare_path(forge_dir: &Path, repo: &str) -> Result<PathBuf> {
    validate_repo_name(repo)?;
    Ok(forge_dir.join(format!("{repo}.git")))
}

fn run_git(args: &[&str], dir: Option<&Path>) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    let out = cmd
        .args(args)
        .output()
        .with_context(|| format!("spawning git {}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub struct BareRepo {
    pub name: String,
    pub path: PathBuf,
    pub default_branch: String,
    pub branches: Vec<String>,
}

pub fn list_bare_repos(forge_dir: &Path) -> Result<Vec<BareRepo>> {
    if !forge_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(forge_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(name) = fname.strip_suffix(".git") else {
            continue;
        };
        if validate_repo_name(name).is_err() {
            continue;
        }
        let default_branch = run_git(
            &["--git-dir", &path.to_string_lossy(), "symbolic-ref", "--short", "HEAD"],
            None,
        )
        .map_or_else(|_| "main".into(), |s| s.trim().to_string());
        let branches = run_git(
            &[
                "--git-dir",
                &path.to_string_lossy(),
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads",
            ],
            None,
        )
        .map_or_default(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToString::to_string)
                .collect()
        });
        out.push(BareRepo {
            name: name.to_string(),
            path,
            default_branch,
            branches,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn init_bare_repo(forge_dir: &Path, name: &str, default_branch: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(forge_dir)?;
    let path = bare_path(forge_dir, name)?;
    if path.exists() {
        return Ok(path);
    }
    let branch = if default_branch.is_empty() {
        "main"
    } else {
        default_branch
    };
    let _ = run_git(&["init", "--bare", "-b", branch, &path.to_string_lossy()], None)?;
    // Enable git-http-backend receive-pack for tailnet pushes
    drop(run_git(
        &[
            "--git-dir",
            &path.to_string_lossy(),
            "config",
            "http.receivepack",
            "true",
        ],
        None,
    ));
    Ok(path)
}

pub fn branch_head_sha(forge_dir: &Path, repo: &str, branch: &str) -> Result<String> {
    let bare = bare_path(forge_dir, repo)?;
    let rev = format!("refs/heads/{branch}");
    let out = run_git(&["--git-dir", &bare.to_string_lossy(), "rev-parse", &rev], None)?;
    Ok(out.trim().to_string())
}

/// The unified diff `base...head`, in a fixed format whatever the repo's or user's git config says: no colour, no
/// external diff tool or textconv, and `a/` / `b/` path prefixes (which `diff_lines` relies on to anchor comments).
pub fn pr_diff(forge_dir: &Path, repo: &str, base: &str, head: &str) -> Result<String> {
    let repo_dir = bare_path(forge_dir, repo)?;
    let range = format!("refs/heads/{base}...refs/heads/{head}");
    run_git(
        &[
            "--git-dir",
            &repo_dir.to_string_lossy(),
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &range,
        ],
        None,
    )
}

/// Merge `head_branch` into `base_branch` in an isolated temporary clone and push back to bare repo.
///
/// Refuses when `head_branch` no longer points at `expected_head` (the SHA whose checks were verified). The push
/// carries `ANVIL_INTERNAL_MERGE=1` so the protection hook accepts it on a protected base branch.
pub fn merge_branch(
    forge_dir: &Path,
    repo: &str,
    head_branch: &str,
    expected_head: &str,
    base_branch: &str,
    message: &str,
) -> Result<String> {
    let bare = bare_path(forge_dir, repo)?;
    if !bare.exists() {
        bail!("bare repo `{repo}` does not exist");
    }
    let tmp = std::env::temp_dir().join(format!(
        "anvil-merge-{repo}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let cleanup = || {
        drop(std::fs::remove_dir_all(&tmp));
    };
    let res = (|| -> Result<String> {
        let bare_s = bare.to_string_lossy().to_string();
        let tmp_s = tmp.to_string_lossy().to_string();
        let _ = run_git(&["clone", "--branch", base_branch, &bare_s, &tmp_s], None)?;
        let _ = run_git(&["config", "user.name", "anvil"], Some(&tmp))?;
        let _ = run_git(&["config", "user.email", "anvil@local"], Some(&tmp))?;
        let _ = run_git(&["fetch", "origin", head_branch], Some(&tmp))?;
        let fetched = run_git(&["rev-parse", "FETCH_HEAD"], Some(&tmp))?;
        if fetched.trim() != expected_head {
            bail!(
                "`{head_branch}` moved to {} after its checks were verified at {expected_head}; retry the merge",
                fetched.trim()
            );
        }
        let _ = run_git(&["merge", "--no-ff", "-m", message, expected_head], Some(&tmp))?;
        let sha = run_git(&["rev-parse", "HEAD"], Some(&tmp))?.trim().to_string();
        let out = Command::new("git")
            .current_dir(&tmp)
            .env(crate::protect::INTERNAL_MERGE_ENV, "1")
            .args(["push", "origin", base_branch])
            .output()
            .context("spawning git push")?;
        if !out.status.success() {
            bail!(
                "git push origin {base_branch} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(sha)
    })();
    cleanup();
    res
}

const LEAK_PARTS: &[(&str, &str)] = &[
    ("gh", "p_"),
    ("github_", "pat_"),
    ("sk-", "ant-"),
    ("sk-", "proj-"),
    ("AK", "IA"),
    ("BEGIN PRIV", "ATE KEY"),
    ("BEGIN RSA PRIV", "ATE KEY"),
    ("BEGIN OPENSSH PRIV", "ATE KEY"),
];

/// Scan a tree or branch head for obvious secret leaks before mirroring to an external remote.
pub fn check_leaks(forge_dir: &Path, repo: &str, branch: &str) -> Result<Vec<String>> {
    let bare = bare_path(forge_dir, repo)?;
    let mut hits = Vec::new();
    for (a, b) in LEAK_PARTS {
        let pat = format!("{a}{b}");
        let out = Command::new("git")
            .args([
                "--git-dir",
                &bare.to_string_lossy(),
                "grep",
                "-I",
                "-l",
                "-F",
                &pat,
                &format!("refs/heads/{branch}"),
            ])
            .output()?;
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines().take(5) {
                hits.push(format!("{pat} in {line}"));
            }
        }
    }
    Ok(hits)
}

pub fn mirror_push(forge_dir: &Path, repo: &str, remote_url: &str, branch: &str, leak_check: bool) -> Result<String> {
    let bare = bare_path(forge_dir, repo)?;
    if !bare.exists() {
        return Err(anyhow!("bare repo `{repo}` does not exist"));
    }
    if leak_check {
        let hits = check_leaks(forge_dir, repo, branch)?;
        if !hits.is_empty() {
            bail!(
                "mirror push refused — potential secret leak detected: {}",
                hits.join("; ")
            );
        }
    }
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let _ = run_git(
        &["--git-dir", &bare.to_string_lossy(), "push", remote_url, &refspec],
        None,
    )?;
    branch_head_sha(forge_dir, repo, branch)
}
