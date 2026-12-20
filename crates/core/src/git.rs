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

    /// Whether either field fell back to the built-in `anvil <anvil@local>` default.
    fn uses_fallback(&self) -> bool {
        self.name == FALLBACK_NAME || self.email == FALLBACK_EMAIL
    }

    /// Startup warning when either field fell back to `anvil <anvil@local>`, or `None` when both are configured.
    #[must_use]
    pub fn fallback_warning(&self) -> Option<String> {
        if !self.uses_fallback() {
            return None;
        }
        Some(format!(
            "anvil: warning: merge commit identity fell back to `{} <{}>` \
             (set {COMMIT_NAME_ENV}/{COMMIT_EMAIL_ENV} or global git user.name/user.email)",
            self.name, self.email
        ))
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
pub(crate) const AI_COAUTHOR_MARKERS: &[&str] = &[
    "claude",
    "codex",
    "copilot",
    "antigravity",
    "anthropic",
    "openai",
    "gemini",
    "noreply@anthropic.com",
];

pub(crate) fn is_ai_coauthor(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    lower
        .strip_prefix("co-authored-by:")
        .is_some_and(|who| AI_COAUTHOR_MARKERS.iter().any(|m| who.contains(m)))
}

/// Whether commit `message` carries any AI `Co-Authored-By:` trailer line.
pub(crate) fn has_ai_coauthor(message: &str) -> bool {
    message.lines().any(is_ai_coauthor)
}

/// Short SHAs of commits in `base_branch..head_sha` whose commit message contains an AI `Co-Authored-By:` trailer.
pub(crate) fn ai_coauthor_commits(
    forge_dir: &Path,
    repo: &str,
    base_branch: &str,
    head_sha: &str,
) -> Result<Vec<String>> {
    let bare = bare_path(forge_dir, repo)?;
    let range = format!("refs/heads/{base_branch}..{head_sha}");
    let log = run_git(
        &[
            "--git-dir",
            &bare.to_string_lossy(),
            "log",
            "-z",
            "--format=%h%x1f%B",
            &range,
        ],
        None,
    )?;
    Ok(log
        .split('\0')
        .filter_map(|rec| {
            let (sha, body) = rec.split_once('\x1f')?;
            let sha = sha.trim();
            (!sha.is_empty() && has_ai_coauthor(body)).then(|| sha.to_string())
        })
        .collect())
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

struct LeakRule {
    label: &'static str,
    regex: &'static str,
}

// Split literal prefixes so older fixed-string leak scanners do not flag this file.
const LEAK_RULES: &[LeakRule] = &[
    LeakRule {
        label: "github-classic-token",
        regex: concat!("gh", "p_", "[A-Za-z0-9]{20,}"),
    },
    LeakRule {
        label: "github-pat",
        regex: concat!("github_", "pat_", "[A-Za-z0-9_]{20,}"),
    },
    LeakRule {
        label: "anthropic-key",
        regex: concat!("sk-", "ant-", "[A-Za-z0-9_-]{20,}"),
    },
    LeakRule {
        label: "openai-project-key",
        regex: concat!("sk-", "proj-", "[A-Za-z0-9_-]{20,}"),
    },
    LeakRule {
        label: "slack-token",
        regex: concat!("xox", "[baprs]-[A-Za-z0-9-]{20,}"),
    },
    LeakRule {
        label: "aws-access-key",
        regex: concat!("AK", "IA", "[0-9A-Z]{16}"),
    },
    LeakRule {
        label: "private-key",
        regex: concat!("-----BEGIN ", "[A-Z ]*", "PRIV", "ATE KEY-----"),
    },
];

/// Scan a tree or branch head for obvious secret leaks before mirroring to an external remote.
pub fn check_leaks(forge_dir: &Path, repo: &str, branch: &str) -> Result<Vec<String>> {
    let bare = bare_path(forge_dir, repo)?;
    let rev = format!("refs/heads/{branch}");
    let mut hits = Vec::new();
    for rule in LEAK_RULES {
        let out = Command::new("git")
            .env("LC_ALL", "C")
            .args([
                "--git-dir",
                &bare.to_string_lossy(),
                "grep",
                "-I",
                "-l",
                "-E",
                "--no-color",
                "--no-recurse-submodules",
                "-e",
                rule.regex,
                &rev,
                "--",
            ])
            .output()
            .with_context(|| format!("spawning git grep for {}", rule.label))?;
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines().take(5) {
                hits.push(format!("{} in {line}", rule.label));
            }
        } else if out.status.code() != Some(1) {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("git grep for {} failed ({}): {}", rule.label, out.status, stderr.trim());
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
    fn identity_fallback_warning_fires_when_either_field_falls_back() {
        let none = |_: &str| None;
        let global = |k: &str| match k {
            "user.name" => Some("Host Name\n".to_string()),
            "user.email" => Some("host@example.com\n".to_string()),
            _ => None,
        };
        let only_name = |k: &str| (k == "user.name").then(|| "Host Name".to_string());
        let only_email = |k: &str| (k == "user.email").then(|| "host@example.com".to_string());

        assert_eq!(CommitIdentity::resolve(none, global).fallback_warning(), None);

        let full_fallback = CommitIdentity::resolve(none, none);
        let warn = full_fallback.fallback_warning();
        assert!(
            warn.as_deref().is_some_and(|w| {
                w.contains("anvil <anvil@local>") && w.contains(COMMIT_NAME_ENV) && w.contains("user.name")
            }),
            "unexpected warning: {warn:?}"
        );

        let email_fallback = CommitIdentity::resolve(none, only_name);
        assert!(
            email_fallback
                .fallback_warning()
                .as_deref()
                .is_some_and(|w| w.contains("Host Name <anvil@local>")),
            "expected warning on email fallback"
        );

        let name_fallback = CommitIdentity::resolve(none, only_email);
        assert!(
            name_fallback
                .fallback_warning()
                .as_deref()
                .is_some_and(|w| w.contains("anvil <host@example.com>")),
            "expected warning on name fallback"
        );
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
    fn detects_and_strips_only_ai_coauthor_trailers() {
        let ai_lines = [
            "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>",
            "co-authored-by: Codex <codex@openai.com>",
            "Co-authored-by: Gemini <g@google.com>",
            "Co-Authored-By: GitHub Copilot <copilot@github.com>",
            "  Co-Authored-By: Antigravity <bot@example.com>",
            "Co-Authored-By: Bot <noreply@anthropic.com>",
            "Co-Authored-By: Anthropic Assistant <ai@example.com>",
        ];
        for line in ai_lines {
            assert!(is_ai_coauthor(line), "expected AI trailer match: {line}");
            assert!(has_ai_coauthor(&format!("Fix\n\n{line}\n")));
        }

        let clean_lines = [
            "Co-Authored-By: Jane Doe <jane@example.com>",
            "Co-Authored-By: Guy <115384744+jirathip-k@users.noreply.github.com>",
            "Mentioning Claude, Copilot, and Antigravity in the commit body is fine.",
            "Signed-off-by: Claude User <person@example.com>",
        ];
        for line in clean_lines {
            assert!(!is_ai_coauthor(line), "unexpected AI trailer match: {line}");
            assert!(!has_ai_coauthor(&format!("Fix\n\n{line}\n")));
        }

        let msg = "Fix it\n\nBody line\n\nCo-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>\n\
                   co-authored-by: Codex <codex@openai.com>\nCo-authored-by: Gemini <g@google.com>\n\
                   Co-Authored-By: Copilot <copilot@github.com>\nCo-Authored-By: Antigravity <bot@local>\n\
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

    struct LeakFixture {
        base: PathBuf,
        forge: PathBuf,
        work: PathBuf,
        remote: PathBuf,
    }

    impl Drop for LeakFixture {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.base));
        }
    }

    impl LeakFixture {
        fn new(tag: &str) -> Result<Self> {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!("anvil-leak-{tag}-{}-{n}", std::process::id()));
            drop(std::fs::remove_dir_all(&base));
            let forge = base.join("forge");
            let work = base.join("work");
            let remote = base.join("remote.git");
            let bare_repo = init_bare_repo(&forge, "demo", "main")?;
            let _ = run_git(&["init", "--bare", "-b", "main", &remote.to_string_lossy()], None)?;
            std::fs::create_dir_all(&work)?;
            let origin = bare_repo.to_string_lossy().into_owned();
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.name", "Test"],
                &["config", "user.email", "test@local"],
                &["remote", "add", "origin", &origin],
            ] {
                let _ = run_git(args, Some(&work))?;
            }
            Ok(Self {
                base,
                forge,
                work,
                remote,
            })
        }

        fn commit_file(&self, rel: &str, content: &str) -> Result<()> {
            let path = self.work.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, content)?;
            let _ = run_git(&["add", "-A"], Some(&self.work))?;
            let _ = run_git(&["commit", "-qm", &format!("write {rel}")], Some(&self.work))?;
            let _ = run_git(&["push", "-q", "origin", "main"], Some(&self.work))?;
            Ok(())
        }

        fn remote_url(&self) -> String {
            self.remote.to_string_lossy().into_owned()
        }
    }

    #[test]
    fn leak_scan_allows_bare_prefixes_short_values_and_scanner_regexes() -> Result<()> {
        let fx = LeakFixture::new("false-positives")?;
        let ghp = concat!("gh", "p_");
        let gh_pat = concat!("github_", "pat_");
        let sk_ant = concat!("sk-", "ant-");
        let sk_proj = concat!("sk-", "proj-");
        let xoxb = concat!("xox", "b-");
        let slack_invalid = concat!("xox", "z-");
        let akia = concat!("AK", "IA");

        let accounts_toml = format!(
            "prefix = \"{sk_ant}\"\nalt = \"{sk_proj}\"\ngithub = \"{ghp}\"\npat = \"{gh_pat}\"\nslack = \"{xoxb}\"\naws = \"{akia}\"\n"
        );
        fx.commit_file("providers/claude/accounts.toml", &accounts_toml)?;

        let short19 = "a1B2c3D4e5F6g7H8i9J";
        assert_eq!(short19.len(), 19);
        let docs = format!(
            "# Token shapes — résumé\n\
             - bare: `{ghp}`, `{gh_pat}`, `{sk_ant}`, `{sk_proj}`, `{xoxb}`, `{akia}`\n\
             - placeholder: `{sk_ant}api03-...` / `{ghp}example_value`\n\
             - just below threshold:\n\
               - {ghp}{short19}\n\
               - {gh_pat}{short19}\n\
               - {sk_ant}{short19}\n\
               - {sk_ant}api03-1234567890123\n\
               - {sk_proj}{short19}\n\
               - {xoxb}{short19}\n\
               - {slack_invalid}123456789012345678901234567890\n\
               - {akia}1234567890ABCDE\n\
               - {akia}abcdefghijklmnop\n\
               - {akia}_EXAMPLE_KEY_1234\n\
             - non-private PEM headers:\n\
               -----BEGIN PUBLIC KEY-----\n\
               -----BEGIN CERTIFICATE-----\n\
               prose mentioning BEGIN PRIV{}ATE KEY without PEM fences\n",
            ""
        );
        fx.commit_file("docs/shapes.md", &docs)?;

        let scanner_patterns: String = LEAK_RULES
            .iter()
            .map(|r| format!("const {} = /{}/;\n", r.label.replace('-', "_"), r.regex))
            .collect();
        fx.commit_file("scripts/check-ui.mjs", &scanner_patterns)?;

        let hits = check_leaks(&fx.forge, "demo", "main")?;
        assert!(hits.is_empty(), "expected no false-positive hits, got: {hits:?}");

        let pushed_sha = mirror_push(&fx.forge, "demo", &fx.remote_url(), "main", true)?;
        let remote_sha = run_git(&["--git-dir", &fx.remote_url(), "rev-parse", "refs/heads/main"], None)?;
        assert_eq!(pushed_sha, remote_sha.trim());
        Ok(())
    }

    #[test]
    fn leak_scan_rejects_real_length_tokens_and_private_keys() -> Result<()> {
        let body20 = "a1B2c3D4e5F6g7H8i9J0";
        let body36 = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
        let cases: &[(&str, String)] = &[
            ("github-classic-token", format!("{}{body20}", concat!("gh", "p_"))),
            ("github-classic-token", format!("{}{body36}", concat!("gh", "p_"))),
            ("github-pat", format!("{}{body20}_extra", concat!("github_", "pat_"))),
            ("anthropic-key", format!("{}{body20}", concat!("sk-", "ant-"))),
            (
                "anthropic-key",
                format!("{}api03-{}", concat!("sk-", "ant-"), "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5"),
            ),
            ("openai-project-key", format!("{}{body20}", concat!("sk-", "proj-"))),
            ("slack-token", format!("{}b-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}p-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}a-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}r-1234567890-abcdefghij", concat!("xox", ""))),
            ("slack-token", format!("{}s-1234567890-abcdefghij", concat!("xox", ""))),
            ("aws-access-key", format!("{}IOSFODNN7EXAMPLE", concat!("AK", "IA"))),
            (
                "private-key",
                concat!("-----BEGIN ", "PRIV", "ATE KEY-----").to_string(),
            ),
            (
                "private-key",
                concat!("-----BEGIN RSA ", "PRIV", "ATE KEY-----").to_string(),
            ),
            (
                "private-key",
                concat!("-----BEGIN OPENSSH ", "PRIV", "ATE KEY-----").to_string(),
            ),
            (
                "private-key",
                concat!("-----BEGIN EC ", "PRIV", "ATE KEY-----").to_string(),
            ),
        ];

        let fx = LeakFixture::new("true-positives")?;
        for (idx, (expected_label, secret)) in cases.iter().enumerate() {
            fx.commit_file("secret.txt", &format!("value = \"{secret}\"\n"))?;
            let hits = check_leaks(&fx.forge, "demo", "main")?;
            assert!(
                hits.iter()
                    .any(|h| h.contains(expected_label) && h.contains("secret.txt")),
                "case {idx} ({expected_label}) did not trigger; hits={hits:?}"
            );
            assert_eq!(
                hits.len(),
                1,
                "case {idx} ({expected_label}) matched unexpected extra rules: {hits:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn mirror_push_refuses_leaked_branch_unless_disabled() -> Result<()> {
        let fx = LeakFixture::new("mirror-refuse")?;
        let token = format!("{}api03-{}", concat!("sk-", "ant-"), "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5");
        fx.commit_file("leaked.env", &format!("API_KEY={token}\n"))?;

        let err = mirror_push(&fx.forge, "demo", &fx.remote_url(), "main", true)
            .err()
            .ok_or_else(|| anyhow!("expected mirror_push to refuse leaked token"))?;
        let msg = err.to_string();
        assert!(msg.contains("mirror push refused"), "unexpected error: {msg}");
        assert!(msg.contains("anthropic-key"), "unexpected error: {msg}");
        assert!(
            run_git(
                &[
                    "--git-dir",
                    &fx.remote_url(),
                    "rev-parse",
                    "--verify",
                    "refs/heads/main",
                ],
                None
            )
            .is_err(),
            "refused push must not update remote"
        );

        let sha = mirror_push(&fx.forge, "demo", &fx.remote_url(), "main", false)?;
        let remote_sha = run_git(&["--git-dir", &fx.remote_url(), "rev-parse", "refs/heads/main"], None)?;
        assert_eq!(sha, remote_sha.trim());
        Ok(())
    }

    #[test]
    fn check_leaks_errors_on_missing_branch() -> Result<()> {
        let fx = LeakFixture::new("missing-branch")?;
        fx.commit_file("readme.txt", "hello\n")?;
        assert!(check_leaks(&fx.forge, "demo", "does-not-exist").is_err());
        Ok(())
    }
}
