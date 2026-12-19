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
    run_git_env(args, dir, &[])
}

fn run_git_env(args: &[&str], dir: Option<&Path>, env: &[(&str, &str)]) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.envs(env.iter().copied());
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

/// Env var overriding the commit author/committer name used for merges.
const COMMIT_NAME_ENV: &str = "ANVIL_COMMIT_NAME";
/// Env var overriding the commit author/committer email used for merges.
const COMMIT_EMAIL_ENV: &str = "ANVIL_COMMIT_EMAIL";
const FALLBACK_NAME: &str = "anvil";
const FALLBACK_EMAIL: &str = "anvil@local";

/// The identity anvil writes merge and squash commits as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

impl CommitIdentity {
    /// The host's identity: `ANVIL_COMMIT_NAME` / `ANVIL_COMMIT_EMAIL`, else the global git `user.name` /
    /// `user.email`, else `anvil <anvil@local>`. Each field resolves on its own.
    pub fn from_host() -> Self {
        Self::resolve(
            |key| std::env::var(key).ok(),
            |key| run_git(&["config", "--global", "--get", key], None).ok(),
        )
    }

    /// [`Self::from_host`] with injected env and global-git-config lookups.
    fn resolve(env: impl Fn(&str) -> Option<String>, git_global: impl Fn(&str) -> Option<String>) -> Self {
        let pick = |env_key: &str, git_key: &str, fallback: &str| {
            [env(env_key), git_global(git_key)]
                .into_iter()
                .flatten()
                .map(|v| v.trim().to_string())
                .find(|v| !v.is_empty())
                .unwrap_or_else(|| fallback.to_string())
        };
        Self {
            name: pick(COMMIT_NAME_ENV, "user.name", FALLBACK_NAME),
            email: pick(COMMIT_EMAIL_ENV, "user.email", FALLBACK_EMAIL),
        }
    }

    /// Author and committer env for a `git commit`/`git merge`; overrides any `GIT_AUTHOR_*` in anvil's own env.
    fn env(&self) -> [(&'static str, &str); 4] {
        [
            ("GIT_AUTHOR_NAME", self.name.as_str()),
            ("GIT_AUTHOR_EMAIL", self.email.as_str()),
            ("GIT_COMMITTER_NAME", self.name.as_str()),
            ("GIT_COMMITTER_EMAIL", self.email.as_str()),
        ]
    }
}

/// How a PR's head lands on its base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeStrategy {
    /// One squashed commit; used for feature branches.
    Squash,
    /// A `--no-ff` merge commit that keeps the head's full ancestry; used to promote `staging`/`main`/`master`.
    NoFf,
}

impl MergeStrategy {
    pub(crate) fn for_head(head_branch: &str) -> Self {
        if matches!(head_branch, "staging" | "main" | "master") {
            Self::NoFf
        } else {
            Self::Squash
        }
    }
}

/// Words that mark a `Co-Authored-By:` trailer as an AI assistant's (matched case-insensitively).
const AI_COAUTHOR_MARKERS: &[&str] = &[
    "claude",
    "codex",
    "anthropic",
    "openai",
    "gemini",
    "noreply@anthropic.com",
];

fn is_ai_coauthor(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    lower
        .strip_prefix("co-authored-by:")
        .is_some_and(|who| AI_COAUTHOR_MARKERS.iter().any(|m| who.contains(m)))
}

/// Drop AI `Co-Authored-By:` trailers from a commit message, then trim trailing blank lines.
fn strip_ai_coauthors(message: &str) -> String {
    let kept: Vec<&str> = message.lines().filter(|l| !is_ai_coauthor(l)).collect();
    kept.join("\n").trim_end().to_string()
}

/// The squash commit message: `subject`, then each squashed commit's message as a `* ` bullet, AI trailers removed.
fn squash_message(subject: &str, commit_messages: &[&str]) -> String {
    let mut msg = strip_ai_coauthors(subject);
    let bullets: Vec<String> = commit_messages
        .iter()
        .map(|m| strip_ai_coauthors(m.trim()))
        .filter(|m| !m.is_empty())
        .map(|m| {
            let mut lines = m.lines();
            let first = lines.next().unwrap_or_default();
            let rest: Vec<String> = lines
                .map(|l| if l.is_empty() { String::new() } else { format!("  {l}") })
                .collect();
            let mut out = format!("* {first}");
            if !rest.is_empty() {
                out.push('\n');
                out.push_str(&rest.join("\n"));
            }
            out
        })
        .collect();
    if !bullets.is_empty() {
        msg.push_str("\n\n");
        msg.push_str(&bullets.join("\n\n"));
    }
    msg
}

/// Merge `head_branch` into `base_branch` in an isolated temporary clone and push back to bare repo.
///
/// Feature heads are squashed into one commit titled `message` (see [`MergeStrategy::for_head`]); `staging`/`main`/
/// `master` heads get a `--no-ff` merge commit so the base keeps the head's full ancestry. Commits are written as
/// `identity`, and AI `Co-Authored-By:` trailers are stripped from the squash message.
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
    identity: &CommitIdentity,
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
        let ident = identity.env();
        let _ = run_git(&["clone", "--branch", base_branch, &bare_s, &tmp_s], None)?;
        let _ = run_git(&["config", "user.name", &identity.name], Some(&tmp))?;
        let _ = run_git(&["config", "user.email", &identity.email], Some(&tmp))?;
        let _ = run_git(&["fetch", "origin", head_branch], Some(&tmp))?;
        let fetched = run_git(&["rev-parse", "FETCH_HEAD"], Some(&tmp))?;
        if fetched.trim() != expected_head {
            bail!(
                "`{head_branch}` moved to {} after its checks were verified at {expected_head}; retry the merge",
                fetched.trim()
            );
        }
        match MergeStrategy::for_head(head_branch) {
            MergeStrategy::NoFf => {
                let _ = run_git_env(&["merge", "--no-ff", "-m", message, expected_head], Some(&tmp), &ident)?;
            }
            MergeStrategy::Squash => squash_commit(&tmp, expected_head, message, &ident)
                .with_context(|| format!("squashing `{head_branch}` into `{base_branch}`"))?,
        }
        let sha = run_git(&["rev-parse", "HEAD"], Some(&tmp))?.trim().to_string();
        push_internal(&tmp, base_branch)?;
        Ok(sha)
    })();
    cleanup();
    res
}

/// In clone `dir`, squash `head` onto the checked-out base as one commit with the [`squash_message`].
fn squash_commit(dir: &Path, head: &str, subject: &str, ident: &[(&str, &str)]) -> Result<()> {
    let range = format!("HEAD..{head}");
    let log = run_git(&["log", "--reverse", "--format=%B%x00", &range], Some(dir))?;
    let commits: Vec<&str> = log.split('\0').collect();
    let _ = run_git_env(&["merge", "--squash", head], Some(dir), ident)?;
    if run_git(&["diff", "--cached", "--quiet"], Some(dir)).is_ok() {
        bail!("no changes to squash");
    }
    let msg = squash_message(subject, &commits);
    let _ = run_git_env(&["commit", "--no-verify", "-m", &msg], Some(dir), ident)?;
    Ok(())
}

/// Push `branch` from clone `dir` with `ANVIL_INTERNAL_MERGE=1`, which the protection hook accepts.
fn push_internal(dir: &Path, branch: &str) -> Result<()> {
    let _ = run_git_env(
        &["push", "origin", branch],
        Some(dir),
        &[(crate::protect::INTERNAL_MERGE_ENV, "1")],
    )?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_prefers_env_then_global_config_then_fallback() {
        let none = |_: &str| None;
        let env = |k: &str| match k {
            COMMIT_NAME_ENV => Some("Env Name".to_string()),
            COMMIT_EMAIL_ENV => Some("env@example.com".to_string()),
            _ => None,
        };
        let global = |k: &str| match k {
            "user.name" => Some("Host Name\n".to_string()),
            "user.email" => Some("host@example.com\n".to_string()),
            _ => None,
        };
        let id = |name: &str, email: &str| CommitIdentity {
            name: name.into(),
            email: email.into(),
        };
        assert_eq!(CommitIdentity::resolve(env, global), id("Env Name", "env@example.com"));
        assert_eq!(
            CommitIdentity::resolve(none, global),
            id("Host Name", "host@example.com")
        );
        assert_eq!(CommitIdentity::resolve(none, none), id("anvil", "anvil@local"));
        // Fields resolve independently; a blank value does not count as set.
        let partial = |k: &str| (k == COMMIT_EMAIL_ENV).then(|| "e@x".to_string());
        let blank = |k: &str| (k == "user.name").then(|| "  ".to_string());
        assert_eq!(CommitIdentity::resolve(partial, blank), id("anvil", "e@x"));
    }

    #[test]
    fn strategy_squashes_feature_heads_only() {
        for head in ["staging", "main", "master"] {
            assert_eq!(MergeStrategy::for_head(head), MergeStrategy::NoFf);
        }
        for head in ["feat/1", "drover/issue-20", "staging-fix", "fix/main"] {
            assert_eq!(MergeStrategy::for_head(head), MergeStrategy::Squash);
        }
    }

    #[test]
    fn strips_only_ai_coauthor_trailers() {
        let msg = "Fix it\n\nBody line\n\nCo-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>\n\
                   co-authored-by: Codex <codex@openai.com>\nCo-authored-by: Gemini <g@google.com>\n\
                   Co-Authored-By: Bot <noreply@anthropic.com>\nCo-Authored-By: Jane Doe <jane@example.com>\n";
        assert_eq!(
            strip_ai_coauthors(msg),
            "Fix it\n\nBody line\n\nCo-Authored-By: Jane Doe <jane@example.com>"
        );
        assert_eq!(
            strip_ai_coauthors("Fix\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n"),
            "Fix"
        );
    }

    #[test]
    fn squash_message_lists_commits_without_ai_trailers() {
        let commits = [
            "one\n\ndetail\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n",
            "two\n",
            "\n",
        ];
        assert_eq!(
            squash_message("Title (#20)", &commits),
            "Title (#20)\n\n* one\n\n  detail\n\n* two"
        );
        assert_eq!(squash_message("Title (#20)", &[]), "Title (#20)");
    }
}
