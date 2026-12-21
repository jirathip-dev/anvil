//! Read-only git browsing over bare repos: branches, trees, blobs, commit logs, commits and compares.
//!
//! Every user-supplied repo name, ref and path is validated before it reaches git, refs are resolved to
//! full commit ids with `--end-of-options`, and tree/blob lookups go through `<sha>:<path>` object
//! syntax, so nothing here touches the filesystem outside the bare repo.

use crate::git::bare_path;
use serde::Serialize;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Largest blob or README returned inline; bigger files report `too_large` with no content.
const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024;
/// Largest unified diff returned inline; longer diffs are cut and flagged `diff_truncated`.
const MAX_DIFF_BYTES: usize = 4 * 1024 * 1024;
/// Largest `--name-status`/`--numstat` output read for a diff's file list (each well over 10k files);
/// past it the list is cut and the response flagged `diff_truncated`.
const MAX_DIFF_STAT_BYTES: usize = 1024 * 1024;
/// Largest git stderr kept for an error message.
const MAX_STDERR_BYTES: u64 = 16 * 1024;
/// Commit log page size when none is given, and the largest page accepted.
pub const DEFAULT_LOG_LIMIT: usize = 50;
pub const MAX_LOG_LIMIT: usize = 500;

const BINARY_SNIFF_BYTES: usize = 8000;
const README_NAMES: &[&str] = &["readme.md", "readme.markdown", "readme", "readme.txt"];

#[derive(Debug)]
pub enum BrowseError {
    /// The request itself is malformed (bad repo name, ref, path or compare spec).
    Invalid(String),
    /// The repo, ref, path or commit does not exist.
    NotFound(String),
    /// git failed for another reason.
    Git(String),
}

impl fmt::Display for BrowseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(m) | Self::NotFound(m) | Self::Git(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for BrowseError {}

pub type BrowseResult<T> = Result<T, BrowseError>;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    pub sha: String,
    pub default: bool,
    /// Commits on this branch that are not on the default branch.
    pub ahead: u64,
    /// Commits on the default branch that are not on this branch.
    pub behind: u64,
    pub summary: String,
    pub author: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    pub path: String,
    /// `"tree"`, `"blob"` or `"commit"` (submodule).
    pub kind: String,
    pub mode: String,
    pub size: Option<u64>,
    pub sha: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Readme {
    pub name: String,
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Tree {
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub commit: String,
    pub path: String,
    pub sha: String,
    pub entries: Vec<TreeEntry>,
    pub readme: Option<Readme>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Blob {
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub commit: String,
    pub path: String,
    pub name: String,
    pub sha: String,
    pub size: u64,
    pub binary: bool,
    pub too_large: bool,
    pub lines: Option<u64>,
    pub content: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CommitSummary {
    pub sha: String,
    pub short_sha: String,
    pub parents: Vec<String>,
    pub author_name: String,
    pub author_email: String,
    pub author_time: i64,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_time: i64,
    pub summary: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub old_path: Option<String>,
    /// `added`, `modified`, `deleted`, `renamed`, `copied`, `type_changed` or `unknown`.
    pub status: String,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub binary: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiffStats {
    pub files_changed: usize,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CommitLog {
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub commit: String,
    pub commits: Vec<CommitSummary>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CommitDetail {
    #[serde(flatten)]
    pub commit: CommitSummary,
    pub files: Vec<FileStat>,
    pub stats: DiffStats,
    pub diff: String,
    pub diff_truncated: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Compare {
    pub base: String,
    pub head: String,
    pub base_sha: String,
    pub head_sha: String,
    pub merge_base: Option<String>,
    /// `true` for `base...head` (diff from the merge base), `false` for `base..head`.
    pub three_dot: bool,
    pub ahead_by: u64,
    pub behind_by: u64,
    pub commits: Vec<CommitSummary>,
    pub files: Vec<FileStat>,
    pub stats: DiffStats,
    pub diff: String,
    pub diff_truncated: bool,
}

// ---------------------------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------------------------

/// Validate a branch, tag or commit-ish typed by a user, following `git check-ref-format` rules plus
/// a ban on leading `-` so nothing can be read as a git option.
pub(crate) fn validate_ref(r: &str) -> BrowseResult<()> {
    if r.is_empty() || r.len() > 4096 || r.starts_with('-') || !crate::git::is_valid_git_refname(r.as_bytes(), true) {
        return Err(BrowseError::Invalid(format!("invalid ref `{r}`")));
    }
    Ok(())
}

/// Validate and normalise a repo-relative path: strips surrounding `/`, rejects `.`/`..` segments,
/// empty segments, backslashes and control characters. Returns `""` for the repo root.
pub(crate) fn normalize_path(p: &str) -> BrowseResult<String> {
    let trimmed = p.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let bad = || BrowseError::Invalid(format!("invalid path `{p}`"));
    if trimmed.len() > 4096 || trimmed.chars().any(|c| c.is_control() || c == '\\') {
        return Err(bad());
    }
    if trimmed
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(bad());
    }
    Ok(trimmed.to_string())
}

fn validate_sha(s: &str) -> BrowseResult<()> {
    if crate::git::is_sha_like(s) {
        Ok(())
    } else {
        Err(BrowseError::Invalid(format!("invalid commit sha `{s}`")))
    }
}

// ---------------------------------------------------------------------------------------------
// git plumbing
// ---------------------------------------------------------------------------------------------

pub(crate) struct Repo {
    pub(crate) name: String,
    git_dir: PathBuf,
}

impl Repo {
    pub(crate) fn open(forge_dir: &Path, name: &str) -> BrowseResult<Self> {
        let git_dir = bare_path(forge_dir, name).map_err(|e| BrowseError::Invalid(e.to_string()))?;
        if !git_dir.is_dir() {
            return Err(BrowseError::NotFound(format!("repo `{name}` not found")));
        }
        Ok(Self {
            name: name.to_string(),
            git_dir,
        })
    }

    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir")
            .arg(&self.git_dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
        cmd
    }

    pub(crate) fn git_failed(&self, args: &[&str], stderr: &[u8]) -> BrowseError {
        BrowseError::Git(format!(
            "git {} failed in `{}`: {}",
            args.first().copied().unwrap_or_default(),
            self.name,
            String::from_utf8_lossy(stderr).trim()
        ))
    }

    /// Run git and return raw stdout, or `None` when git exits non-zero.
    pub(crate) fn try_bytes(&self, args: &[&str]) -> BrowseResult<Option<Vec<u8>>> {
        let out = self
            .command(args)
            .output()
            .map_err(|e| BrowseError::Git(format!("spawning git: {e}")))?;
        Ok(out.status.success().then_some(out.stdout))
    }

    pub(crate) fn bytes(&self, args: &[&str]) -> BrowseResult<Vec<u8>> {
        let out = self
            .command(args)
            .output()
            .map_err(|e| BrowseError::Git(format!("spawning git: {e}")))?;
        if !out.status.success() {
            return Err(self.git_failed(args, &out.stderr));
        }
        Ok(out.stdout)
    }

    /// Run git reading at most `max` bytes of stdout, for output whose size the caller can't bound
    /// up front (diffs). Once the cap is hit git is killed, so no more than `max` bytes are ever held,
    /// and the output is cut back to the last `boundary` byte so no partial record or line is
    /// returned. Returns `(stdout, truncated)`.
    fn bytes_capped(&self, args: &[&str], max: usize, boundary: u8) -> BrowseResult<(Vec<u8>, bool)> {
        let spawn_err = |e: std::io::Error| BrowseError::Git(format!("spawning git: {e}"));
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(spawn_err)?;
        // Drain stderr on its own thread so a chatty git can't block on a full stderr pipe while we
        // read stdout; only the head is kept.
        let stderr = child.stderr.take();
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(err) = stderr {
                drop(err.take(MAX_STDERR_BYTES).read_to_end(&mut buf));
            }
            buf
        });
        let mut out = Vec::new();
        let read = child.stdout.take().map_or(Ok(0), |stdout| {
            let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
            stdout.take(limit).read_to_end(&mut out)
        });
        let truncated = out.len() > max;
        if truncated {
            // Ignore the result: git may already have exited on its own.
            drop(child.kill());
        }
        let status = child.wait().map_err(spawn_err)?;
        let stderr = stderr_reader.join().unwrap_or_default();
        read.map_err(|e| BrowseError::Git(format!("reading git output: {e}")))?;
        if truncated {
            let keep = out
                .get(..max)
                .and_then(|head| head.iter().rposition(|&b| b == boundary))
                .map_or(0, |i| i.saturating_add(1));
            out.truncate(keep);
            return Ok((out, true));
        }
        if !status.success() {
            return Err(self.git_failed(args, &stderr));
        }
        Ok((out, false))
    }

    pub(crate) fn text(&self, args: &[&str]) -> BrowseResult<String> {
        Ok(String::from_utf8_lossy(&self.bytes(args)?).into_owned())
    }

    /// Return the full symbolic ref of `HEAD` (preserving its ref namespace, e.g. `refs/heads/main`
    /// or `refs/tags/release`), falling back to `refs/heads/main` when `HEAD` is detached or unreadable.
    pub(crate) fn default_ref(&self) -> String {
        self.try_bytes(&["symbolic-ref", "HEAD"])
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).trim_end_matches(['\r', '\n']).to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "refs/heads/main".into())
    }

    /// Shorten `full_ref` to the shortest router-accepted name that Git resolves unambiguously
    /// under `ref_rev_parse_rules` without colliding with full-length object IDs, reserved
    /// revision syntax, higher-tier browse-URL prefixes, or same/higher-tier descendants.
    pub(crate) fn shorten_ref_name(&self, full_ref: &str) -> String {
        crate::git::shorten_ref_in_bare(&self.git_dir, full_ref)
    }

    fn resolve_verified_commit(&self, label: &str, spec: &str) -> BrowseResult<String> {
        self.try_bytes(&["rev-parse", "--verify", "--quiet", "--end-of-options", spec])?
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrowseError::NotFound(format!("ref `{label}` not found in `{}`", self.name)))
    }

    /// Resolve an exact full refname (e.g. `refs/heads/release`) to its direct object id without
    /// Git's `ref_rev_parse_rules` fallback.
    fn exact_ref_oid(&self, full_ref: &str) -> BrowseResult<Option<String>> {
        if !crate::git::is_valid_git_refname(full_ref.as_bytes(), true) || full_ref.starts_with('-') {
            return Err(BrowseError::Invalid(format!("invalid ref `{full_ref}`")));
        }
        Ok(self
            .try_bytes(&["show-ref", "--verify", "--hash", "--", full_ref])?
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .filter(|s| !s.is_empty()))
    }

    /// Resolve a validated ref (branch, tag or sha) to a full commit id.
    pub(crate) fn resolve_commit(&self, r: &str) -> BrowseResult<String> {
        validate_ref(r)?;
        self.resolve_verified_commit(r, &format!("{r}^{{commit}}"))
    }

    /// Resolve an exact full refname (e.g. `refs/heads/release`, `refs/tags/release`, `refs/custom/x`)
    /// to a full commit id, requiring exact ref existence before peeling to a commit.
    pub(crate) fn resolve_full_ref_commit(&self, full_ref: &str) -> BrowseResult<String> {
        let Some(oid) = self.exact_ref_oid(full_ref)? else {
            return Err(BrowseError::NotFound(format!(
                "ref `{full_ref}` not found in `{}`",
                self.name
            )));
        };
        self.resolve_verified_commit(full_ref, &format!("{oid}^{{commit}}"))
    }

    /// Resolve an explicit ref or (when `None`/empty) `HEAD`'s exact full ref namespace, returning
    /// `(unambiguous_ref, commit_sha)`.
    pub(crate) fn resolve_ref_or_default(&self, git_ref: Option<&str>) -> BrowseResult<(String, String)> {
        if let Some(r) = git_ref.filter(|r| !r.is_empty()) {
            Ok((r.to_string(), self.resolve_commit(r)?))
        } else {
            let full_ref = self.default_ref();
            let commit = self.resolve_full_ref_commit(&full_ref)?;
            Ok((self.shorten_ref_name(&full_ref), commit))
        }
    }

    fn object_type(&self, commit: &str, path: &str) -> BrowseResult<Option<String>> {
        let spec = format!("{commit}:{path}");
        Ok(self
            .try_bytes(&["cat-file", "-t", &spec])?
            .map(|b| String::from_utf8_lossy(&b).trim().to_string()))
    }

    /// Ref prefixes accepted in `<ref>/<path>` routes, split into three tiers:
    /// - `canonical`: exact full refnames (`refs/...`), so canonical refnames always round-trip
    ///   even when a local branch or tag is named `refs` or starts with `refs/`.
    /// - `primary`: stripped local branches (`refs/heads/*`) and tags (`refs/tags/*`), preserving
    ///   `<branch>/<path>` and `<tag>/<path>` precedence over shortened namespace aliases.
    /// - `fallback`: namespace-qualified (`heads/...`, `tags/...`, `remotes/...`) and non-SHA-prefixed
    ///   custom (`<ns>/...`) forms, excluding stripped remote names and SHA-prefixed custom aliases so
    ///   existing `<branch>/<path>` and `<sha>/<path>` URLs cannot be hijacked.
    fn resolvable_refs(&self) -> BrowseResult<(Vec<String>, Vec<String>, Vec<String>)> {
        let out = self.text(&["for-each-ref", "--format=%(refname)", "refs"])?;
        let mut canonical = Vec::new();
        let mut primary = Vec::new();
        let mut fallback = Vec::new();
        for full in out.lines().filter(|l| !l.is_empty()) {
            canonical.push(full.to_string());
            if let Some(stripped) = full.strip_prefix("refs/heads/").filter(|s| !s.is_empty()) {
                primary.push(stripped.to_string());
                fallback.push(format!("heads/{stripped}"));
            } else if let Some(stripped) = full.strip_prefix("refs/tags/").filter(|s| !s.is_empty()) {
                primary.push(stripped.to_string());
                fallback.push(format!("tags/{stripped}"));
            } else if let Some(stripped) = full.strip_prefix("refs/remotes/").filter(|s| !s.is_empty()) {
                fallback.push(format!("remotes/{stripped}"));
            } else if let Some(rest) = full.strip_prefix("refs/").filter(|s| !s.is_empty()) {
                if !crate::git::starts_with_sha_segment(rest) {
                    fallback.push(rest.to_string());
                }
            }
        }
        canonical.sort_unstable();
        canonical.dedup();
        primary.sort_unstable();
        primary.dedup();
        fallback.sort_unstable();
        fallback.dedup();
        Ok((canonical, primary, fallback))
    }
}

fn parse_u64(s: &str) -> u64 {
    s.trim().parse().unwrap_or(0)
}

fn parse_i64(s: &str) -> i64 {
    s.trim().parse().unwrap_or(0)
}

fn longest_ref_prefix<'a>(refs: &'a [String], rest: &str) -> Option<&'a str> {
    refs.iter()
        .filter(|r| rest == r.as_str() || rest.strip_prefix(r.as_str()).is_some_and(|tail| tail.starts_with('/')))
        .max_by_key(|r| r.len())
        .map(String::as_str)
}

/// Split `<ref>/<path>` where the ref may itself contain `/`. Canonical full refnames (`refs/...`)
/// win first, then stripped local branches/tags (longest match), then namespace-qualified / custom
/// fallback refs; otherwise the first segment is taken as the ref (e.g. a commit sha).
fn split_ref_path(repo: &Repo, rest: &str) -> BrowseResult<(String, String)> {
    let rest = rest.trim_matches('/');
    if rest.is_empty() {
        return Err(BrowseError::Invalid("missing ref".into()));
    }
    let (canonical, primary, fallback) = repo.resolvable_refs()?;
    let best = longest_ref_prefix(&canonical, rest)
        .or_else(|| longest_ref_prefix(&primary, rest))
        .or_else(|| longest_ref_prefix(&fallback, rest));
    let (r, path) = match best {
        Some(r) => (r.to_string(), rest.get(r.len()..).unwrap_or_default()),
        None => match rest.split_once('/') {
            Some((r, p)) => (r.to_string(), p),
            None => (rest.to_string(), ""),
        },
    };
    Ok((r, normalize_path(path)?))
}

fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// NUL-sniff only (like git): non-UTF-8 text such as Latin-1 is still shown, decoded lossily.
pub(crate) fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_SNIFF_BYTES).any(|b| *b == 0)
}

fn count_lines(text: &str) -> u64 {
    u64::try_from(text.lines().count()).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------------------------
// Branches
// ---------------------------------------------------------------------------------------------

pub fn list_branches(forge_dir: &Path, repo: &str) -> BrowseResult<Vec<Branch>> {
    let repo = Repo::open(forge_dir, repo)?;
    let default_full_ref = repo.default_ref();
    let default_commit = repo.resolve_full_ref_commit(&default_full_ref).ok();
    let out = repo.text(&[
        "for-each-ref",
        "--format=%(refname:lstrip=2)%00%(objectname)%00%(contents:subject)%00%(authorname)%00%(committerdate:unix)",
        "refs/heads",
    ])?;
    let mut branches = Vec::new();
    for line in out.lines().filter(|l| !l.is_empty()) {
        let mut f = line.split('\0');
        let name = f.next().unwrap_or_default().to_string();
        let sha = f.next().unwrap_or_default().to_string();
        let summary = f.next().unwrap_or_default().to_string();
        let author = f.next().unwrap_or_default().to_string();
        let timestamp = parse_i64(f.next().unwrap_or_default());
        let is_default = default_full_ref.strip_prefix("refs/heads/") == Some(name.as_str());
        let (behind, ahead) = if is_default {
            (0, 0)
        } else if let Some(ref base_sha) = default_commit {
            let range = format!("{base_sha}...{sha}");
            let counts = repo.text(&["rev-list", "--left-right", "--count", &range, "--"])?;
            let mut it = counts.split_whitespace();
            (
                parse_u64(it.next().unwrap_or_default()),
                parse_u64(it.next().unwrap_or_default()),
            )
        } else {
            (0, 0)
        };
        branches.push(Branch {
            name,
            sha,
            default: is_default,
            ahead,
            behind,
            summary,
            author,
            timestamp,
        });
    }
    branches.sort_by(|a, b| b.default.cmp(&a.default).then(b.timestamp.cmp(&a.timestamp)));
    Ok(branches)
}

// ---------------------------------------------------------------------------------------------
// Tree / blob
// ---------------------------------------------------------------------------------------------

/// List a directory. `rest` is `<ref>` or `<ref>/<path>`; refs containing `/` are resolved against
/// the repo's branches and tags.
pub fn tree(forge_dir: &Path, repo: &str, rest: &str) -> BrowseResult<Tree> {
    let repo = Repo::open(forge_dir, repo)?;
    let (git_ref, path) = split_ref_path(&repo, rest)?;
    let commit = repo.resolve_commit(&git_ref)?;
    match repo.object_type(&commit, &path)?.as_deref() {
        Some("tree") => {}
        Some(_) => return Err(BrowseError::Invalid(format!("`{path}` is not a directory"))),
        None => return Err(BrowseError::NotFound(format!("path `{path}` not found at `{git_ref}`"))),
    }
    let spec = format!("{commit}:{path}");
    let sha = repo
        .text(&["rev-parse", "--verify", "--end-of-options", &spec])?
        .trim()
        .to_string();
    let raw = repo.bytes(&["ls-tree", "-l", "-z", "--end-of-options", &sha])?;
    let mut entries = Vec::new();
    for rec in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rec = String::from_utf8_lossy(rec);
        let Some((meta, name)) = rec.split_once('\t') else {
            continue;
        };
        let mut m = meta.split_whitespace();
        let mode = m.next().unwrap_or_default().to_string();
        let kind = m.next().unwrap_or_default().to_string();
        let obj = m.next().unwrap_or_default().to_string();
        let size = m.next().and_then(|s| s.parse::<u64>().ok());
        entries.push(TreeEntry {
            name: name.to_string(),
            path: join_path(&path, name),
            kind,
            mode,
            size,
            sha: obj,
        });
    }
    entries.sort_by(|a, b| {
        (a.kind != "tree")
            .cmp(&(b.kind != "tree"))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let readme = find_readme(&repo, &entries)?;
    Ok(Tree {
        git_ref,
        commit,
        path,
        sha,
        entries,
        readme,
    })
}

fn find_readme(repo: &Repo, entries: &[TreeEntry]) -> BrowseResult<Option<Readme>> {
    for want in README_NAMES {
        let Some(e) = entries
            .iter()
            .find(|e| e.kind == "blob" && e.name.to_lowercase() == *want)
        else {
            continue;
        };
        if e.size.is_some_and(|s| s > MAX_BLOB_BYTES) {
            return Ok(None);
        }
        let bytes = repo.bytes(&["cat-file", "blob", &e.sha])?;
        if is_binary(&bytes) {
            return Ok(None);
        }
        return Ok(Some(Readme {
            name: e.name.clone(),
            path: e.path.clone(),
            content: String::from_utf8_lossy(&bytes).into_owned(),
        }));
    }
    Ok(None)
}

/// Read a file. `rest` is `<ref>/<path>`.
pub fn blob(forge_dir: &Path, repo: &str, rest: &str) -> BrowseResult<Blob> {
    let repo = Repo::open(forge_dir, repo)?;
    let (git_ref, path) = split_ref_path(&repo, rest)?;
    if path.is_empty() {
        return Err(BrowseError::Invalid("missing file path".into()));
    }
    let commit = repo.resolve_commit(&git_ref)?;
    match repo.object_type(&commit, &path)?.as_deref() {
        Some("blob") => {}
        Some(_) => return Err(BrowseError::Invalid(format!("`{path}` is not a file"))),
        None => return Err(BrowseError::NotFound(format!("path `{path}` not found at `{git_ref}`"))),
    }
    let spec = format!("{commit}:{path}");
    let sha = repo
        .text(&["rev-parse", "--verify", "--end-of-options", &spec])?
        .trim()
        .to_string();
    let size = parse_u64(&repo.text(&["cat-file", "-s", &sha])?);
    let name = path.rsplit('/').next().unwrap_or_default().to_string();
    let too_large = size > MAX_BLOB_BYTES;
    let (binary, content, lines) = if too_large {
        (false, None, None)
    } else {
        let bytes = repo.bytes(&["cat-file", "blob", &sha])?;
        if is_binary(&bytes) {
            (true, None, None)
        } else {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let lines = count_lines(&text);
            (false, Some(text), Some(lines))
        }
    };
    Ok(Blob {
        git_ref,
        commit,
        path,
        name,
        sha,
        size,
        binary,
        too_large,
        lines,
        content,
    })
}

// ---------------------------------------------------------------------------------------------
// Commits
// ---------------------------------------------------------------------------------------------

const LOG_FORMAT: &str = "--format=%H%x00%h%x00%P%x00%an%x00%ae%x00%at%x00%cn%x00%ce%x00%ct%x00%s%x00%b%x1e";

fn parse_log(raw: &str) -> Vec<CommitSummary> {
    raw.split('\x1e')
        .map(|r| r.trim_start_matches('\n'))
        .filter(|r| !r.is_empty())
        .map(|rec| {
            let mut f = rec.split('\0');
            let mut next = || f.next().unwrap_or_default().to_string();
            CommitSummary {
                sha: next(),
                short_sha: next(),
                parents: next().split_whitespace().map(str::to_string).collect(),
                author_name: next(),
                author_email: next(),
                author_time: parse_i64(&next()),
                committer_name: next(),
                committer_email: next(),
                committer_time: parse_i64(&next()),
                summary: next(),
                body: next().trim_end().to_string(),
            }
        })
        .collect()
}

/// Commit log reachable from `git_ref` (may contain `/`), newest first.
pub fn commits(forge_dir: &Path, repo: &str, git_ref: &str, limit: usize, skip: usize) -> BrowseResult<CommitLog> {
    let repo = Repo::open(forge_dir, repo)?;
    let git_ref = git_ref.trim_matches('/').to_string();
    let commit = repo.resolve_commit(&git_ref)?;
    let limit = limit.clamp(1, MAX_LOG_LIMIT);
    let n = format!("--max-count={}", limit.saturating_add(1));
    let s = format!("--skip={skip}");
    let raw = repo.text(&["log", LOG_FORMAT, &n, &s, "--end-of-options", &commit, "--"])?;
    let mut commits = parse_log(&raw);
    let has_more = commits.len() > limit;
    commits.truncate(limit);
    Ok(CommitLog {
        git_ref,
        commit,
        commits,
        has_more,
    })
}

fn status_name(code: &str) -> &'static str {
    match code.chars().next() {
        Some('A') => "added",
        Some('M') => "modified",
        Some('D') => "deleted",
        Some('R') => "renamed",
        Some('C') => "copied",
        Some('T') => "type_changed",
        _ => "unknown",
    }
}

/// Parse `--name-status -z` and `--numstat -z` output for the same diff into per-file stats.
fn parse_file_stats(name_status: &[u8], numstat: &[u8]) -> Vec<FileStat> {
    let ns = String::from_utf8_lossy(name_status);
    let mut toks = ns.split('\0').filter(|t| !t.is_empty());
    let mut files = Vec::new();
    while let Some(code) = toks.next() {
        let first = toks.next().unwrap_or_default().to_string();
        let (path, old_path) = if code.starts_with('R') || code.starts_with('C') {
            (toks.next().unwrap_or_default().to_string(), Some(first))
        } else {
            (first, None)
        };
        if path.is_empty() {
            // The last record of a capped listing, cut before its path.
            break;
        }
        files.push(FileStat {
            path,
            old_path,
            status: status_name(code).to_string(),
            additions: None,
            deletions: None,
            binary: false,
        });
    }

    let num = String::from_utf8_lossy(numstat);
    let mut toks = num.split('\0');
    while let Some(rec) = toks.next() {
        if rec.is_empty() {
            continue;
        }
        let mut f = rec.splitn(3, '\t');
        let add = f.next().unwrap_or_default();
        let del = f.next().unwrap_or_default();
        let inline_path = f.next().unwrap_or_default();
        let path = if inline_path.is_empty() {
            // rename/copy: `add\tdel\t\0old\0new`
            toks.nth(1).unwrap_or_default()
        } else {
            inline_path
        };
        if let Some(file) = files
            .iter_mut()
            .find(|f| f.path == path && f.additions.is_none() && !f.binary)
        {
            if add == "-" {
                file.binary = true;
            } else {
                file.additions = Some(parse_u64(add));
                file.deletions = Some(parse_u64(del));
            }
        }
    }
    files
}

fn diff_stats(files: &[FileStat]) -> DiffStats {
    DiffStats {
        files_changed: files.len(),
        additions: files.iter().filter_map(|f| f.additions).sum(),
        deletions: files.iter().filter_map(|f| f.deletions).sum(),
    }
}

/// Output caps for [`diff_parts`]: the patch, and each of the two file-stat passes.
#[derive(Clone, Copy)]
struct DiffCaps {
    patch: usize,
    stats: usize,
}

const DIFF_CAPS: DiffCaps = DiffCaps {
    patch: MAX_DIFF_BYTES,
    stats: MAX_DIFF_STAT_BYTES,
};

/// `(files, diff, truncated)` for `git diff <revs>`. Every pass streams through
/// [`Repo::bytes_capped`], so a huge diff costs at most the caps in memory; `truncated` is set when
/// the patch or the file list was cut (the stats then cover only the files listed).
fn diff_parts(repo: &Repo, revs: &[&str], caps: DiffCaps) -> BrowseResult<(Vec<FileStat>, String, bool)> {
    let run = |mode: &[&str], max: usize, boundary: u8| -> BrowseResult<(Vec<u8>, bool)> {
        let mut args: Vec<&str> = vec!["diff", "-M", "--no-color", "--no-ext-diff", "--no-textconv"];
        args.extend_from_slice(mode);
        args.push("--end-of-options");
        args.extend_from_slice(revs);
        args.push("--");
        repo.bytes_capped(&args, max, boundary)
    };
    let (name_status, ns_cut) = run(&["--name-status", "-z"], caps.stats, 0)?;
    let (numstat, num_cut) = run(&["--numstat", "-z"], caps.stats, 0)?;
    let files = parse_file_stats(&name_status, &numstat);
    let (patch, patch_cut) = run(&["--patch"], caps.patch, b'\n')?;
    let diff = String::from_utf8_lossy(&patch).into_owned();
    Ok((files, diff, ns_cut || num_cut || patch_cut))
}

/// Single commit metadata plus diff against its first parent (or the empty tree for a root commit).
pub fn commit(forge_dir: &Path, repo: &str, sha: &str) -> BrowseResult<CommitDetail> {
    let repo = Repo::open(forge_dir, repo)?;
    validate_sha(sha)?;
    let full = repo.resolve_commit(sha)?;
    let raw = repo.text(&["log", LOG_FORMAT, "--max-count=1", "--end-of-options", &full, "--"])?;
    let summary = parse_log(&raw)
        .into_iter()
        .next()
        .ok_or_else(|| BrowseError::NotFound(format!("commit `{sha}` not found")))?;
    let empty_tree;
    let base = if let Some(p) = summary.parents.first() {
        p.as_str()
    } else {
        // stdin is null under `output()`, so this hashes the empty tree in the repo's object format.
        empty_tree = repo.text(&["hash-object", "-t", "tree", "--stdin"])?.trim().to_string();
        empty_tree.as_str()
    };
    let (files, diff, diff_truncated) = diff_parts(&repo, &[base, &full], DIFF_CAPS)?;
    Ok(CommitDetail {
        stats: diff_stats(&files),
        commit: summary,
        files,
        diff,
        diff_truncated,
    })
}

/// Compare two refs. `spec` is `base...head` (changes since the merge base, like a PR) or
/// `base..head` (straight tree diff). Commits listed are those on `head` not on `base`.
pub fn compare(forge_dir: &Path, repo: &str, spec: &str, limit: usize) -> BrowseResult<Compare> {
    let repo = Repo::open(forge_dir, repo)?;
    let spec = spec.trim_matches('/');
    let (base, head, three_dot) = if let Some((b, h)) = spec.split_once("...") {
        (b, h, true)
    } else if let Some((b, h)) = spec.split_once("..") {
        (b, h, false)
    } else {
        return Err(BrowseError::Invalid(format!(
            "invalid compare spec `{spec}` (want `base...head` or `base..head`)"
        )));
    };
    let base_sha = repo.resolve_commit(base)?;
    let head_sha = repo.resolve_commit(head)?;
    let merge_base = repo
        .try_bytes(&["merge-base", "--end-of-options", &base_sha, &head_sha])?
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|s| !s.is_empty());

    let range = format!("{base_sha}...{head_sha}");
    let counts = repo.text(&["rev-list", "--left-right", "--count", "--end-of-options", &range, "--"])?;
    let mut it = counts.split_whitespace();
    let behind_by = parse_u64(it.next().unwrap_or_default());
    let ahead_by = parse_u64(it.next().unwrap_or_default());

    let n = format!("--max-count={}", limit.clamp(1, MAX_LOG_LIMIT));
    let excl = format!("^{base_sha}");
    let raw = repo.text(&["log", LOG_FORMAT, &n, "--end-of-options", &head_sha, &excl, "--"])?;
    let commits = parse_log(&raw);

    let (files, diff, diff_truncated) = match (&merge_base, three_dot) {
        (Some(mb), true) => diff_parts(&repo, &[mb, &head_sha], DIFF_CAPS)?,
        (None, true) => {
            return Err(BrowseError::Invalid(format!(
                "`{base}` and `{head}` share no history; use `{base}..{head}`"
            )))
        }
        (_, false) => diff_parts(&repo, &[&base_sha, &head_sha], DIFF_CAPS)?,
    };
    Ok(Compare {
        base: base.to_string(),
        head: head.to_string(),
        base_sha,
        head_sha,
        merge_base,
        three_dot,
        ahead_by,
        behind_by,
        commits,
        stats: diff_stats(&files),
        files,
        diff,
        diff_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, Result};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_base(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("anvil-browse-{tag}-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        base
    }

    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let st = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .status()?;
        anyhow::ensure!(st.success(), "git {args:?} failed");
        Ok(())
    }

    /// Bare `demo.git` with `main` (README + src/lib.rs + bin.dat) and `feat/x` one commit ahead
    /// (edits lib.rs, renames notes.txt, adds docs/new.md) while `main` gains one commit too.
    fn fixture(tag: &str) -> Result<(PathBuf, PathBuf)> {
        let base = temp_base(tag);
        let forge = base.join("forge");
        let work = base.join("work");
        std::fs::create_dir_all(&forge)?;
        std::fs::create_dir_all(work.join("src"))?;
        git(&forge, &["init", "--bare", "-b", "main", "demo.git"])?;
        git(&work, &["init", "-b", "main"])?;
        git(&work, &["config", "user.name", "t"])?;
        git(&work, &["config", "user.email", "t@local"])?;
        std::fs::write(work.join("README.md"), "# Demo\n\nhello\n")?;
        std::fs::write(work.join("src/lib.rs"), "fn a() {}\nfn b() {}\n")?;
        std::fs::write(
            work.join("notes.txt"),
            "some notes that are long enough to be a rename\n",
        )?;
        std::fs::write(work.join("bin.dat"), [0u8, 1, 2, 3, 0, 255])?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-m", "init", "-m", "first body"])?;
        git(
            &work,
            &["remote", "add", "origin", &forge.join("demo.git").to_string_lossy()],
        )?;
        git(&work, &["checkout", "-b", "feat/x"])?;
        std::fs::write(work.join("src/lib.rs"), "fn a() {}\nfn b2() {}\nfn c() {}\n")?;
        std::fs::create_dir_all(work.join("docs"))?;
        std::fs::write(work.join("docs/new.md"), "new\n")?;
        git(&work, &["mv", "notes.txt", "NOTES.txt"])?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-m", "feat work"])?;
        git(&work, &["checkout", "main"])?;
        std::fs::write(work.join("main.txt"), "main only\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-m", "main work"])?;
        git(&work, &["push", "origin", "main", "feat/x"])?;
        Ok((base, forge))
    }

    #[test]
    fn validation_rejects_traversal_and_options() {
        for bad in [
            "",
            "-x",
            "--upload-pack=x",
            "a..b",
            "a b",
            "a:b",
            "x^{tree}",
            "a~1",
            "@",
            "a/.b",
            ".a",
            "a.lock",
            "a.lock/b",
        ] {
            assert!(validate_ref(bad).is_err(), "{bad:?} should be rejected");
        }
        for ok in [
            "main",
            "feat/x",
            "v1.0",
            "drover/issue-3",
            "abc123",
            "main.LOCK",
            "foo.LOCK/bar",
            "a\u{00a0}b",
        ] {
            assert!(validate_ref(ok).is_ok(), "{ok:?} should be accepted");
        }
        for bad in ["../etc", "a/../b", "a//b", "./a", "a\\b", "a\0b"] {
            assert!(normalize_path(bad).is_err(), "{bad:?} should be rejected");
        }
        assert_eq!(normalize_path("/src/lib.rs/").ok(), Some("src/lib.rs".into()));
        assert_eq!(normalize_path("").ok(), Some(String::new()));
        assert!(validate_sha("zzzz").is_err());
        assert!(validate_sha("-abc").is_err());
    }

    #[test]
    fn branches_report_default_and_ahead_behind() -> Result<()> {
        let (base, forge) = fixture("branches")?;
        let branches = list_branches(&forge, "demo")?;
        assert_eq!(branches.len(), 2);
        let main = branches.first().ok_or_else(|| anyhow!("no branches"))?;
        assert!(main.default);
        assert_eq!((main.name.as_str(), main.summary.as_str()), ("main", "main work"));
        let feat = branches
            .iter()
            .find(|b| b.name == "feat/x")
            .ok_or_else(|| anyhow!("no feat/x"))?;
        assert_eq!((feat.ahead, feat.behind), (1, 1));
        assert_eq!(feat.timestamp, 1_767_225_600);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn tree_lists_dirs_first_with_readme_and_slashed_refs() -> Result<()> {
        let (base, forge) = fixture("tree")?;
        let root = tree(&forge, "demo", "main")?;
        assert_eq!(root.path, "");
        let names: Vec<&str> = root.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["src", "bin.dat", "main.txt", "notes.txt", "README.md"]);
        assert_eq!(root.entries.first().map(|e| e.kind.as_str()), Some("tree"));
        assert!(root.readme.as_ref().is_some_and(|r| r.content.starts_with("# Demo")));

        let sub = tree(&forge, "demo", "feat/x/src")?;
        assert_eq!((sub.git_ref.as_str(), sub.path.as_str()), ("feat/x", "src"));
        assert_eq!(sub.entries.first().map(|e| e.path.as_str()), Some("src/lib.rs"));
        assert!(sub.readme.is_none());
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn blob_reads_text_and_flags_binary() -> Result<()> {
        let (base, forge) = fixture("blob")?;
        let b = blob(&forge, "demo", "feat/x/src/lib.rs")?;
        assert!(!b.binary);
        assert_eq!((b.lines, b.name.as_str()), (Some(3), "lib.rs"));
        assert!(b.content.as_deref().is_some_and(|c| c.contains("fn c()")));
        let bin = blob(&forge, "demo", "main/bin.dat")?;
        assert!(bin.binary && bin.content.is_none());
        assert_eq!(bin.size, 6);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn branch_and_tag_sharing_a_name_still_browse() -> Result<()> {
        let (base, forge) = fixture("same-name")?;
        git(&forge.join("demo.git"), &["tag", "feat/x", "main"])?;
        let branches = list_branches(&forge, "demo")?;
        let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["main", "feat/x"]);
        let (canonical, primary, fallback) = Repo::open(&forge, "demo")?.resolvable_refs()?;
        assert!(canonical.iter().any(|r| r == "refs/heads/feat/x"));
        assert!(canonical.iter().any(|r| r == "refs/tags/feat/x"));
        assert!(primary.iter().any(|r| r == "feat/x"));
        assert!(primary.iter().any(|r| r == "main"));
        assert!(!primary.iter().any(|r| r == "heads/feat/x" || r == "tags/feat/x"));
        assert!(fallback.iter().any(|r| r == "heads/feat/x"));
        assert!(fallback.iter().any(|r| r == "tags/feat/x"));
        let sub = tree(&forge, "demo", "feat/x/src")?;
        assert_eq!((sub.git_ref.as_str(), sub.path.as_str()), ("feat/x", "src"));
        let qualified = tree(&forge, "demo", "heads/feat/x/src")?;
        assert_eq!(
            (qualified.git_ref.as_str(), qualified.path.as_str()),
            ("heads/feat/x", "src")
        );
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn non_utf8_text_is_not_binary() {
        assert!(!is_binary(b"caf\xe9 au lait\n"));
        assert!(is_binary(b"a\0b"));
    }

    #[test]
    fn tree_and_blob_errors_are_typed() -> Result<()> {
        let (base, forge) = fixture("errors")?;
        assert!(matches!(
            tree(&forge, "demo", "main/nope"),
            Err(BrowseError::NotFound(_))
        ));
        assert!(matches!(tree(&forge, "demo", "nope"), Err(BrowseError::NotFound(_))));
        assert!(matches!(
            tree(&forge, "demo", "main/../x"),
            Err(BrowseError::Invalid(_))
        ));
        assert!(matches!(blob(&forge, "demo", "main/src"), Err(BrowseError::Invalid(_))));
        assert!(matches!(blob(&forge, "demo", "main"), Err(BrowseError::Invalid(_))));
        assert!(matches!(
            tree(&forge, "demo", "main/README.md"),
            Err(BrowseError::Invalid(_))
        ));
        assert!(matches!(tree(&forge, "../demo", "main"), Err(BrowseError::Invalid(_))));
        assert!(matches!(tree(&forge, "missing", "main"), Err(BrowseError::NotFound(_))));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn commit_log_pages_and_root_commit_diff() -> Result<()> {
        let (base, forge) = fixture("log")?;
        let page = commits(&forge, "demo", "main", 1, 0)?;
        assert_eq!(page.commits.len(), 1);
        assert!(page.has_more);
        let all = commits(&forge, "demo", "main", DEFAULT_LOG_LIMIT, 0)?;
        assert_eq!(all.commits.len(), 2);
        assert!(!all.has_more);
        let first = all.commits.last().ok_or_else(|| anyhow!("no commits"))?;
        assert_eq!((first.summary.as_str(), first.body.as_str()), ("init", "first body"));
        assert_eq!(first.parents, Vec::<String>::new());
        assert_eq!(commits(&forge, "demo", "main", 10, 1)?.commits.first(), Some(first));

        let root = commit(&forge, "demo", &first.sha)?;
        assert_eq!(root.stats.files_changed, 4);
        assert!(root.files.iter().all(|f| f.status == "added"));
        assert!(root.files.iter().any(|f| f.path == "bin.dat" && f.binary));
        assert!(root.diff.contains("+# Demo"));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn commit_detail_has_renames_and_numstat() -> Result<()> {
        let (base, forge) = fixture("commit")?;
        let log = commits(&forge, "demo", "feat/x", 10, 0)?;
        let tip = log.commits.first().ok_or_else(|| anyhow!("no tip"))?;
        let detail = commit(&forge, "demo", &tip.short_sha)?;
        assert_eq!(detail.commit.sha, tip.sha);
        assert!(detail
            .files
            .iter()
            .any(|f| f.status == "renamed" && f.path == "NOTES.txt" && f.old_path.as_deref() == Some("notes.txt")));
        let lib = detail
            .files
            .iter()
            .find(|f| f.path == "src/lib.rs")
            .ok_or_else(|| anyhow!("no lib.rs"))?;
        assert_eq!(
            (lib.status.as_str(), lib.additions, lib.deletions),
            ("modified", Some(2), Some(1))
        );
        assert_eq!((detail.stats.additions, detail.stats.deletions), (3, 1));
        assert!(matches!(commit(&forge, "demo", "main"), Err(BrowseError::Invalid(_))));
        assert!(matches!(
            commit(&forge, "demo", "deadbeef"),
            Err(BrowseError::NotFound(_))
        ));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn compare_three_dot_and_two_dot() -> Result<()> {
        let (base, forge) = fixture("compare")?;
        let cmp = compare(&forge, "demo", "main...feat/x", DEFAULT_LOG_LIMIT)?;
        assert!(cmp.three_dot);
        assert_eq!((cmp.ahead_by, cmp.behind_by, cmp.commits.len()), (1, 1, 1));
        assert!(
            !cmp.files.iter().any(|f| f.path == "main.txt"),
            "3-dot diff excludes base-only changes"
        );
        assert!(cmp.diff.contains("+fn c() {}"));
        let two = compare(&forge, "demo", "main..feat/x", DEFAULT_LOG_LIMIT)?;
        assert!(two.files.iter().any(|f| f.path == "main.txt" && f.status == "deleted"));
        assert!(matches!(
            compare(&forge, "demo", "main", 10),
            Err(BrowseError::Invalid(_))
        ));
        assert!(matches!(
            compare(&forge, "demo", "main...-x", 10),
            Err(BrowseError::Invalid(_))
        ));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn capped_diff_stops_reading_at_the_cap() -> Result<()> {
        let (base, forge) = fixture("capped")?;
        let repo = Repo::open(&forge, "demo")?;
        let main = repo.resolve_commit("main")?;
        let feat = repo.resolve_commit("feat/x")?;
        let revs = [main.as_str(), feat.as_str()];

        let (full_files, full_diff, cut) = diff_parts(&repo, &revs, DIFF_CAPS)?;
        assert!(!cut);
        assert!(full_files.len() >= 3);

        let caps = DiffCaps { patch: 64, stats: 30 };
        let (files, diff, cut) = diff_parts(&repo, &revs, caps)?;
        assert!(cut);
        assert!(diff.len() <= 64 && diff.ends_with('\n') && full_diff.starts_with(&diff));
        assert!(!files.is_empty() && files.len() < full_files.len());
        assert!(files.iter().all(|f| !f.path.is_empty()));

        // Far more output than the cap: git is killed and only the cut head is kept.
        let mut args = vec!["log", "--patch", "--no-color", "--end-of-options"];
        args.extend_from_slice(&revs);
        let (head, cut) = repo.bytes_capped(&args, 10, b'\n')?;
        assert!(cut && head.len() <= 10);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn capped_read_reports_git_failure() -> Result<()> {
        let (base, forge) = fixture("capped-err")?;
        let repo = Repo::open(&forge, "demo")?;
        let res = repo.bytes_capped(&["diff", "--end-of-options", "no-such-ref", "--"], 1024, b'\n');
        assert!(matches!(res, Err(BrowseError::Git(m)) if m.contains("no-such-ref")));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn empty_repo_has_no_branches() -> Result<()> {
        let base = temp_base("empty");
        let forge = base.join("forge");
        std::fs::create_dir_all(&forge)?;
        git(&forge, &["init", "--bare", "-b", "main", "empty.git"])?;
        assert_eq!(list_branches(&forge, "empty")?, []);
        assert!(matches!(tree(&forge, "empty", "main"), Err(BrowseError::NotFound(_))));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn missing_default_ref_does_not_resolve_nested_branch_in_browse() -> Result<()> {
        let (base, forge) = fixture("missing-default-nested")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;

        git(&git_dir, &["update-ref", "refs/heads/refs/heads/missing", &main_sha])?;
        git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/missing"])?;

        assert!(matches!(
            repo.resolve_full_ref_commit("refs/heads/missing"),
            Err(BrowseError::NotFound(_))
        ));
        assert!(matches!(
            repo.resolve_ref_or_default(None),
            Err(BrowseError::NotFound(_))
        ));

        let branches = list_branches(&forge, "demo")?;
        assert!(branches.iter().all(|b| !b.default && b.ahead == 0 && b.behind == 0));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn ambiguous_default_ref_round_trips_through_browse_and_peels_annotated_tags() -> Result<()> {
        let (base, forge) = fixture("ambig-default-browse")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        assert_ne!(main_sha, feat_sha);

        // Branch `release` -> feat_sha, annotated tag `release` -> main_sha.
        git(&git_dir, &["update-ref", "refs/heads/release", &feat_sha])?;
        git(
            &git_dir,
            &[
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@e",
                "tag",
                "-a",
                "release",
                "-m",
                "annotated release tag",
                &main_sha,
            ],
        )?;
        git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/release"])?;

        let (adv_ref, commit) = repo.resolve_ref_or_default(None)?;
        assert_eq!(adv_ref, "heads/release");
        assert_eq!(commit, feat_sha);
        assert_eq!(
            repo.resolve_ref_or_default(Some(&adv_ref))?,
            ("heads/release".into(), feat_sha.clone())
        );

        // Disambiguated ref works in tree/blob routes and selects the branch commit, not the tag.
        let t = tree(&forge, "demo", "heads/release/src")?;
        assert_eq!(
            (t.git_ref.as_str(), t.commit.as_str(), t.path.as_str()),
            ("heads/release", feat_sha.as_str(), "src")
        );
        let b = blob(&forge, "demo", "heads/release/src/lib.rs")?;
        assert_eq!(b.commit, feat_sha);
        assert!(b.content.as_deref().is_some_and(|c| c.contains("fn c()")));

        // `list_branches` still marks `release` as the default branch.
        let branches = list_branches(&forge, "demo")?;
        let rel = branches
            .iter()
            .find(|br| br.name == "release")
            .ok_or_else(|| anyhow!("missing release branch"))?;
        assert!(rel.default);

        // Point HEAD at the annotated tag `refs/tags/release`: peels to `main_sha` and advertises `tags/release`.
        git(&git_dir, &["symbolic-ref", "HEAD", "refs/tags/release"])?;
        let (tag_ref, tag_commit) = repo.resolve_ref_or_default(None)?;
        assert_eq!(tag_ref, "tags/release");
        assert_eq!(tag_commit, main_sha);
        assert_eq!(
            repo.resolve_ref_or_default(Some(&tag_ref))?,
            ("tags/release".into(), main_sha.clone())
        );
        let branches_when_tag_head = list_branches(&forge, "demo")?;
        assert!(branches_when_tag_head.iter().all(|br| !br.default));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn remote_and_custom_refs_do_not_hijack_branch_directory_browse_urls() -> Result<()> {
        let (base, forge) = fixture("remote-ref-hijack")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        assert_ne!(main_sha, feat_sha);

        // `main` has directory `src/`. Create a remote ref `refs/remotes/main/src` and a custom
        // ref `refs/main/src` pointing at the divergent commit `feat_sha`, plus a remote ref
        // whose remote name matches a commit SHA prefix.
        let short_sha = main_sha.get(..7).ok_or_else(|| anyhow!("short sha"))?;
        git(&git_dir, &["update-ref", "refs/remotes/main/src", &feat_sha])?;
        git(&git_dir, &["update-ref", "refs/main/src", &feat_sha])?;
        git(
            &git_dir,
            &["update-ref", &format!("refs/remotes/{short_sha}/src"), &feat_sha],
        )?;

        // Existing `<branch>/<dir>` URL still opens `src` on `main`, not the root of the remote ref.
        let t = tree(&forge, "demo", "main/src")?;
        assert_eq!(
            (t.git_ref.as_str(), t.commit.as_str(), t.path.as_str()),
            ("main", main_sha.as_str(), "src")
        );
        let b = blob(&forge, "demo", "main/src/lib.rs")?;
        assert_eq!(b.commit, main_sha);
        assert!(b.content.as_deref().is_some_and(|c| !c.contains("fn c()")));

        // `<sha>/<dir>` URL is also not hijacked by `refs/remotes/<sha>/<dir>`.
        let sha_tree = tree(&forge, "demo", &format!("{short_sha}/src"))?;
        assert_eq!(
            (
                sha_tree.git_ref.as_str(),
                sha_tree.commit.as_str(),
                sha_tree.path.as_str()
            ),
            (short_sha, main_sha.as_str(), "src")
        );

        // Qualified remote and full custom refs remain explicitly browsable.
        for qualified in ["remotes/main/src", "refs/remotes/main/src", "refs/main/src"] {
            let rt = tree(&forge, "demo", qualified)?;
            assert_eq!(
                (rt.git_ref.as_str(), rt.commit.as_str(), rt.path.as_str()),
                (qualified, feat_sha.as_str(), "")
            );
        }
        let remote_sub = tree(&forge, "demo", "remotes/main/src/src")?;
        assert_eq!(
            (
                remote_sub.git_ref.as_str(),
                remote_sub.commit.as_str(),
                remote_sub.path.as_str()
            ),
            ("remotes/main/src", feat_sha.as_str(), "src")
        );

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn sha_shaped_default_branch_round_trips_through_browse() -> Result<()> {
        let (base, forge) = fixture("sha-default-browse")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        assert_ne!(main_sha, feat_sha);

        // Name a branch after `main_sha` (an existing 40-char hex commit), pointing at `feat_sha`.
        let sha_branch = format!("refs/heads/{main_sha}");
        git(&git_dir, &["update-ref", &sha_branch, &feat_sha])?;
        git(&git_dir, &["symbolic-ref", "HEAD", &sha_branch])?;

        let expected = format!("heads/{main_sha}");
        let (adv_ref, commit) = repo.resolve_ref_or_default(None)?;
        assert_eq!(adv_ref, expected);
        assert_eq!(commit, feat_sha);
        assert_eq!(
            repo.resolve_ref_or_default(Some(&adv_ref))?,
            (expected.clone(), feat_sha.clone())
        );

        let t = tree(&forge, "demo", &format!("{adv_ref}/src"))?;
        assert_eq!(
            (t.git_ref.as_str(), t.commit.as_str(), t.path.as_str()),
            (adv_ref.as_str(), feat_sha.as_str(), "src")
        );
        let b = blob(&forge, "demo", &format!("{adv_ref}/src/lib.rs"))?;
        assert_eq!(b.commit, feat_sha);
        assert!(b.content.as_deref().is_some_and(|c| c.contains("fn c()")));

        // A colliding `refs/heads/heads/<main_sha>` falls back to the full refname and still round-trips.
        git(
            &git_dir,
            &["update-ref", &format!("refs/heads/heads/{main_sha}"), &main_sha],
        )?;
        let (full_adv, full_commit) = repo.resolve_ref_or_default(None)?;
        assert_eq!(full_adv, sha_branch);
        assert_eq!(full_commit, feat_sha);
        assert_eq!(
            repo.resolve_ref_or_default(Some(&full_adv))?,
            (sha_branch, feat_sha.clone())
        );

        // Non-existent 40-char hex branch and reserved `@` / `-dash` branch names also qualify and round-trip.
        let missing_hex = "deadbeef".repeat(5);
        for (branch, expected_ref) in [
            (missing_hex.as_str(), format!("heads/{missing_hex}")),
            ("@", "heads/@".to_string()),
            ("-dash", "heads/-dash".to_string()),
        ] {
            let full = format!("refs/heads/{branch}");
            git(&git_dir, &["update-ref", &full, &feat_sha])?;
            git(&git_dir, &["symbolic-ref", "HEAD", &full])?;
            let (adv, c) = repo.resolve_ref_or_default(None)?;
            assert_eq!(adv, expected_ref);
            assert_eq!(c, feat_sha);
            assert_eq!(
                repo.resolve_ref_or_default(Some(&adv))?,
                (expected_ref, feat_sha.clone())
            );
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn qualified_ref_aliases_do_not_hijack_branch_paths() -> Result<()> {
        let (base, forge) = fixture("branch-path-precedence")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        assert_ne!(main_sha, feat_sha);

        // Branches `heads` and `tags` at `main_sha` (which contains `src/lib.rs`), plus divergent
        // branch `src` and tag `src` at `feat_sha`.
        for (refname, sha) in [
            ("refs/heads/heads", main_sha.as_str()),
            ("refs/heads/tags", main_sha.as_str()),
            ("refs/heads/src", feat_sha.as_str()),
            ("refs/tags/src", feat_sha.as_str()),
        ] {
            git(&git_dir, &["update-ref", refname, sha])?;
        }

        // `heads/src` and `tags/src` must open directory `src` on branches `heads` / `tags`,
        // not the root of branch/tag `src`.
        for (url, expected_ref) in [("heads/src", "heads"), ("tags/src", "tags")] {
            let t = tree(&forge, "demo", url)?;
            assert_eq!(
                (t.git_ref.as_str(), t.commit.as_str(), t.path.as_str()),
                (expected_ref, main_sha.as_str(), "src")
            );
            let b = blob(&forge, "demo", &format!("{url}/lib.rs"))?;
            assert_eq!(b.commit, main_sha);
            assert!(b.content.as_deref().is_some_and(|c| !c.contains("fn c()")));
        }

        // Full refnames remain browsable via fallback, and ambiguous `refs/heads/src` (shadowed
        // by branch `heads`) advertises `refs/heads/src` and round-trips cleanly.
        git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/src"])?;
        let (adv_ref, commit) = repo.resolve_ref_or_default(None)?;
        assert_eq!(adv_ref, "refs/heads/src");
        assert_eq!(commit, feat_sha);
        let t = tree(&forge, "demo", &adv_ref)?;
        assert_eq!(
            (t.git_ref.as_str(), t.commit.as_str(), t.path.as_str()),
            ("refs/heads/src", feat_sha.as_str(), "")
        );
        let sub = tree(&forge, "demo", &format!("{adv_ref}/src"))?;
        assert_eq!(
            (sub.git_ref.as_str(), sub.commit.as_str(), sub.path.as_str()),
            ("refs/heads/src", feat_sha.as_str(), "src")
        );

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    fn assert_default_ref_round_trips(
        forge: &Path,
        repo: &Repo,
        head_ref: &str,
        expected_ref: &str,
        expected_sha: &str,
    ) -> Result<()> {
        let git_dir = forge.join("demo.git");
        git(&git_dir, &["symbolic-ref", "HEAD", head_ref])?;
        let repos = crate::git::list_bare_repos(forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, expected_ref);
        assert_eq!(
            repo.resolve_ref_or_default(None)?,
            (expected_ref.to_string(), expected_sha.to_string())
        );

        let root = tree(forge, "demo", &demo.default_branch)?;
        assert_eq!(
            (root.git_ref.as_str(), root.commit.as_str(), root.path.as_str()),
            (expected_ref, expected_sha, "")
        );
        let sub = tree(forge, "demo", &format!("{}/src", demo.default_branch))?;
        assert_eq!(
            (sub.git_ref.as_str(), sub.commit.as_str(), sub.path.as_str()),
            (expected_ref, expected_sha, "src")
        );
        let b = blob(forge, "demo", &format!("{}/src/lib.rs", demo.default_branch))?;
        assert_eq!(b.commit, expected_sha);
        assert!(b.content.as_deref().is_some_and(|c| c.contains("fn c()")));
        Ok(())
    }

    #[test]
    fn remote_default_ref_round_trips_through_browse() -> Result<()> {
        let (base, forge) = fixture("remote-default-browse")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        assert_ne!(main_sha, feat_sha);

        for (full_ref, expected) in [
            ("refs/remotes/origin/topic", "remotes/origin/topic"),
            ("refs/remotes/origin/HEAD", "remotes/origin/HEAD"),
        ] {
            git(&git_dir, &["update-ref", full_ref, &feat_sha])?;
            assert_default_ref_round_trips(&forge, &repo, full_ref, expected, &feat_sha)?;
        }

        // If a local branch `remotes` exists, `remotes/origin/topic` is shadowed so the advertised
        // default ref promotes to `refs/remotes/origin/topic` and still round-trips.
        git(&git_dir, &["update-ref", "refs/heads/remotes", &main_sha])?;
        assert_default_ref_round_trips(
            &forge,
            &repo,
            "refs/remotes/origin/topic",
            "refs/remotes/origin/topic",
            &feat_sha,
        )?;

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn sha_browse_urls_preserve_precedence_over_custom_ref_aliases() -> Result<()> {
        let (base, forge) = fixture("sha-custom-ref-precedence")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        let short_sha = main_sha.get(..7).ok_or_else(|| anyhow!("short sha"))?;
        assert_ne!(main_sha, feat_sha);

        let full_custom = format!("refs/{main_sha}/src");
        let short_custom = format!("refs/{short_sha}/src");
        git(&git_dir, &["update-ref", &full_custom, &feat_sha])?;
        git(&git_dir, &["update-ref", &short_custom, &feat_sha])?;

        // Both full and abbreviated `<sha>/src` URLs must browse `src` at `main_sha`, not the
        // divergent custom ref's root tree.
        for sha_ref in [main_sha.as_str(), short_sha] {
            let t = tree(&forge, "demo", &format!("{sha_ref}/src"))?;
            assert_eq!(
                (t.git_ref.as_str(), t.commit.as_str(), t.path.as_str()),
                (sha_ref, main_sha.as_str(), "src")
            );
            let b = blob(&forge, "demo", &format!("{sha_ref}/src/lib.rs"))?;
            assert_eq!(b.commit, main_sha);
            assert!(b.content.as_deref().is_some_and(|c| !c.contains("fn c()")));
        }

        // Full custom refs remain explicitly browsable and round-trip when HEAD points at them.
        for full_ref in [full_custom.as_str(), short_custom.as_str()] {
            assert_default_ref_round_trips(&forge, &repo, full_ref, full_ref, &feat_sha)?;
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn advertised_full_default_ref_round_trips_when_refs_branch_exists() -> Result<()> {
        let (base, forge) = fixture("refs-branch-shadow")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        assert_ne!(main_sha, feat_sha);

        // Branches `main` (`feat_sha`), `heads` (`main_sha`), `refs` (`main_sha`), and tag `main`
        // (`main_sha`) force the advertised default ref for `HEAD -> refs/heads/main` to the full
        // refname `refs/heads/main`.
        for (refname, sha) in [
            ("refs/heads/main", feat_sha.as_str()),
            ("refs/tags/main", main_sha.as_str()),
            ("refs/heads/heads", main_sha.as_str()),
            ("refs/heads/refs", main_sha.as_str()),
            ("refs/heads/remotes", main_sha.as_str()),
            ("refs/remotes/origin/topic", feat_sha.as_str()),
            ("refs/refs/heads/main/topic", feat_sha.as_str()),
        ] {
            git(&git_dir, &["update-ref", refname, sha])?;
        }

        for full_ref in [
            "refs/heads/main",
            "refs/remotes/origin/topic",
            "refs/refs/heads/main/topic",
        ] {
            assert_default_ref_round_trips(&forge, &repo, full_ref, full_ref, &feat_sha)?;
        }

        // Browsing paths on branch `refs` and `heads` still resolves to those branches.
        for (branch_url, expected_ref) in [("refs/src", "refs"), ("heads/src", "heads")] {
            let t = tree(&forge, "demo", branch_url)?;
            assert_eq!(
                (t.git_ref.as_str(), t.commit.as_str(), t.path.as_str()),
                (expected_ref, main_sha.as_str(), "src")
            );
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn git_valid_uppercase_lock_and_nbsp_branches_list_and_browse() -> Result<()> {
        let (base, forge) = fixture("lock-and-nbsp-browse")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let feat_sha = repo.resolve_commit("feat/x")?;

        let nbsp_branch = "feat\u{00a0}x";
        for branch in ["main.LOCK", nbsp_branch] {
            git(&git_dir, &["update-ref", &format!("refs/heads/{branch}"), &feat_sha])?;
        }

        let repos = crate::git::list_bare_repos(&forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        let listed_branches = list_branches(&forge, "demo")?;
        for branch in ["main.LOCK", nbsp_branch] {
            assert!(
                demo.branches.iter().any(|b| b == branch),
                "missing `{branch}` in bare repo listing"
            );
            assert!(
                listed_branches.iter().any(|b| b.name == branch),
                "missing `{branch}` in browse::list_branches"
            );

            let root = tree(&forge, "demo", branch)?;
            assert_eq!(
                (root.git_ref.as_str(), root.commit.as_str(), root.path.as_str()),
                (branch, feat_sha.as_str(), "")
            );
            let sub = tree(&forge, "demo", &format!("{branch}/src"))?;
            assert_eq!(
                (sub.git_ref.as_str(), sub.commit.as_str(), sub.path.as_str()),
                (branch, feat_sha.as_str(), "src")
            );
            let b = blob(&forge, "demo", &format!("{branch}/src/lib.rs"))?;
            assert_eq!(b.commit, feat_sha);
            assert!(b.content.as_deref().is_some_and(|c| c.contains("fn c()")));
            let log = commits(&forge, "demo", branch, 5, 0)?;
            assert_eq!(log.commit, feat_sha);
            let cmp = compare(&forge, "demo", &format!("main..{branch}"), 10)?;
            assert_eq!(cmp.head_sha, feat_sha);
            let search = crate::search::search_repo(&forge, "demo", "fn c", Some(branch), None)?;
            assert_eq!(search.commit, feat_sha);
            assert!(search.matches.iter().any(|m| m.path == "src/lib.rs"));
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn descendant_collisions_promote_advertised_default_refs_and_preserve_browse_urls() -> Result<()> {
        let (base, forge) = fixture("descendant-ref-collisions")?;
        let git_dir = forge.join("demo.git");
        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let feat_sha = repo.resolve_commit("feat/x")?;
        assert_ne!(main_sha, feat_sha);

        // Default branch `release` (`feat_sha`), matching tag `release` (`main_sha`), and
        // descendant branch `heads/release/src` (`main_sha`): advertising `heads/release` would
        // cause browsing `heads/release/src` to open branch `heads/release/src`'s root instead of
        // `release`'s `src` directory. Must promote to `refs/heads/release` across loose & packed.
        for (refname, sha) in [
            ("refs/heads/release", feat_sha.as_str()),
            ("refs/tags/release", main_sha.as_str()),
            ("refs/heads/heads/release/src", main_sha.as_str()),
            ("refs/heads/refs/heads/release/src", main_sha.as_str()),
            ("refs/remotes/origin/topic", feat_sha.as_str()),
            ("refs/heads/remotes/origin/topic/src", main_sha.as_str()),
            ("refs/custom/topic", feat_sha.as_str()),
            ("refs/tags/custom/topic/src", main_sha.as_str()),
        ] {
            git(&git_dir, &["update-ref", refname, sha])?;
        }

        for packed in [false, true] {
            if packed {
                git(&git_dir, &["pack-refs", "--all", "--prune"])?;
            }
            for full_ref in ["refs/heads/release", "refs/remotes/origin/topic", "refs/custom/topic"] {
                assert_default_ref_round_trips(&forge, &repo, full_ref, full_ref, &feat_sha)?;
            }
            // The colliding branch `heads/release/src` remains directly browsable at its own root.
            let colliding = tree(&forge, "demo", "heads/release/src")?;
            assert_eq!(
                (
                    colliding.git_ref.as_str(),
                    colliding.commit.as_str(),
                    colliding.path.as_str()
                ),
                ("heads/release/src", main_sha.as_str(), "")
            );
            // Branch `refs/heads/refs/heads/release/src` is shadowed in canonical tier by
            // `refs/heads/release`, so it advertises `heads/refs/heads/release/src` and round-trips.
            let nested = tree(&forge, "demo", "heads/refs/heads/release/src")?;
            assert_eq!(
                (nested.git_ref.as_str(), nested.commit.as_str(), nested.path.as_str()),
                ("heads/refs/heads/release/src", main_sha.as_str(), "")
            );
        }

        // Primary-tier descendant collision: branch `release` without exact tag `refs/tags/release`,
        // but with descendant tag `refs/tags/release/src`, must promote to `heads/release`.
        for refname in [
            "refs/tags/release",
            "refs/heads/heads/release/src",
            "refs/heads/refs/heads/release/src",
        ] {
            git(&git_dir, &["update-ref", "-d", refname])?;
        }
        git(&git_dir, &["update-ref", "refs/tags/release/src", &main_sha])?;
        assert_default_ref_round_trips(&forge, &repo, "refs/heads/release", "heads/release", &feat_sha)?;
        let tag_root = tree(&forge, "demo", "release/src")?;
        assert_eq!(
            (
                tag_root.git_ref.as_str(),
                tag_root.commit.as_str(),
                tag_root.path.as_str()
            ),
            ("release/src", main_sha.as_str(), "")
        );

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    fn assert_refs_branch_browsing(
        forge: &Path,
        git_dir: &Path,
        repo: &Repo,
        main_sha: &str,
        refs_sha: &str,
        mode: &str,
    ) -> Result<()> {
        let repos = crate::git::list_bare_repos(forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, "heads/refs", "{mode}");
        assert!(demo.branches.iter().any(|b| b == "heads/refs"), "{mode}");
        assert!(!demo.branches.iter().any(|b| b == "refs"), "{mode}");

        let nested = blob(forge, "demo", &format!("{}/heads/main/file", demo.default_branch))?;
        assert_eq!(
            (
                nested.git_ref.as_str(),
                nested.commit.as_str(),
                nested.path.as_str(),
                nested.content.as_deref()
            ),
            ("heads/refs", refs_sha, "heads/main/file", Some("from-refs-branch\n")),
            "{mode}"
        );
        let (default_resolved, default_commit) = repo.resolve_ref_or_default(None)?;
        assert_eq!(
            (default_resolved.as_str(), default_commit.as_str()),
            ("heads/refs", refs_sha),
            "{mode}"
        );

        // When branch `heads` also exists, `refs/heads/refs` promotes all the way to canonical.
        git(git_dir, &["update-ref", "refs/heads/heads", main_sha])?;
        let repos = crate::git::list_bare_repos(forge)?;
        let demo = repos.first().ok_or_else(|| anyhow!("expected demo"))?;
        assert_eq!(demo.default_branch, "refs/heads/refs", "{mode} shadowed");
        let nested = blob(forge, "demo", &format!("{}/heads/main/file", demo.default_branch))?;
        assert_eq!(
            (
                nested.git_ref.as_str(),
                nested.commit.as_str(),
                nested.path.as_str(),
                nested.content.as_deref()
            ),
            (
                "refs/heads/refs",
                refs_sha,
                "heads/main/file",
                Some("from-refs-branch\n")
            ),
            "{mode} shadowed"
        );
        git(git_dir, &["update-ref", "-d", "refs/heads/heads"])?;
        Ok(())
    }

    #[test]
    fn branch_named_refs_browses_paths_overlapping_canonical_refs() -> Result<()> {
        let base = std::env::temp_dir().join(format!(
            "anvil-browse-refs-branch-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let forge = base.join("forge");
        let work = base.join("work");
        std::fs::create_dir_all(&work)?;
        crate::git::init_bare_repo(&forge, "demo", "main")?;
        let git_dir = forge.join("demo.git");

        git(&work, &["init", "-b", "main"])?;
        git(&work, &["config", "user.name", "t"])?;
        git(&work, &["config", "user.email", "t@local"])?;
        std::fs::write(work.join("file"), "from-main\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-m", "main commit"])?;
        git(&work, &["checkout", "-b", "refs"])?;
        std::fs::create_dir_all(work.join("heads/main"))?;
        std::fs::write(work.join("heads/main/file"), "from-refs-branch\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-m", "refs commit"])?;
        git(&work, &["remote", "add", "origin", &git_dir.to_string_lossy()])?;
        git(&work, &["push", "origin", "main", "refs"])?;
        git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/refs"])?;

        let repo = Repo::open(&forge, "demo")?;
        let main_sha = repo.resolve_commit("main")?;
        let refs_sha = crate::git::branch_head_sha(&forge, "demo", "refs")?;
        assert_ne!(main_sha, refs_sha);

        for mode in ["loose", "packed", "reftable"] {
            if mode == "packed" {
                git(&git_dir, &["pack-refs", "--all", "--prune"])?;
            } else if mode == "reftable" && git(&git_dir, &["refs", "migrate", "--ref-format=reftable"]).is_err() {
                break;
            }
            assert_refs_branch_browsing(&forge, &git_dir, &repo, &main_sha, &refs_sha, mode)?;
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }
}
