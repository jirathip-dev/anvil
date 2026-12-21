//! Code and file search over bare repos: filenames via `git ls-tree`, file content via `git grep`.
//!
//! The query is always a literal, case-insensitive string handed to git after `-e`, so it can't be read as an option
//! or a regex; refs go through [`browse`](crate::browse) validation and resolve to a full commit id first. git's
//! output is streamed and git is killed as soon as the result limit is reached, so a search for a common word in a
//! large repo costs no more than the rows it returns.

use crate::browse::{BrowseError, BrowseResult, Repo};
use crate::git::list_bare_repos;
use serde::Serialize;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{ChildStdout, Stdio};

/// Rows per list (`files`, `matches`) when no limit is given, and the largest limit accepted.
pub(crate) const DEFAULT_SEARCH_LIMIT: usize = 100;
pub(crate) const MAX_SEARCH_LIMIT: usize = 1000;
/// Longest query accepted, in bytes.
pub(crate) const MAX_QUERY_BYTES: usize = 256;
/// Longest matched line returned; longer lines (minified code) are cut at a char boundary.
const MAX_LINE_BYTES: usize = 500;
/// Longest path read from git; longer paths are cut.
const MAX_PATH_BYTES: usize = 4096;
/// Largest git stderr kept for an error message.
const MAX_STDERR_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileHit {
    pub repo: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LineMatch {
    pub repo: String,
    pub path: String,
    /// 1-based line number.
    pub line: u64,
    pub text: String,
}

/// Search results for one repo at one ref.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RepoSearch {
    pub repo: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub commit: String,
    pub query: String,
    pub files: Vec<FileHit>,
    pub matches: Vec<LineMatch>,
    /// `true` when either list hit the limit and more results exist.
    pub truncated: bool,
}

/// Search results across every hosted repo, each searched at its default branch.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GlobalSearch {
    pub query: String,
    pub files: Vec<FileHit>,
    pub matches: Vec<LineMatch>,
    /// `true` when either list hit the limit and more results exist in some repo.
    pub truncated: bool,
    /// Repos that were searched (empty repos without a default branch are skipped).
    pub repos_searched: usize,
    /// Repos that could not be searched (corrupt or unreadable); their results are missing, the rest are kept.
    pub repos_failed: Vec<RepoFailure>,
}

/// A repo the cross-repo search had to skip, and why.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RepoFailure {
    pub repo: String,
    pub error: String,
}

/// Validate a search query: 1..=[`MAX_QUERY_BYTES`] bytes, not blank, no control characters.
pub(crate) fn validate_query(q: &str) -> BrowseResult<()> {
    if q.trim().is_empty() {
        return Err(BrowseError::Invalid("search query is empty".into()));
    }
    if q.len() > MAX_QUERY_BYTES {
        return Err(BrowseError::Invalid(format!(
            "search query is longer than {MAX_QUERY_BYTES} bytes"
        )));
    }
    if q.chars().any(char::is_control) {
        return Err(BrowseError::Invalid("search query contains control characters".into()));
    }
    Ok(())
}

fn clamp_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT)
}

/// Search one repo's filenames and file content at `git_ref` (its default branch when `None`).
pub fn search_repo(
    forge_dir: &Path,
    repo: &str,
    query: &str,
    git_ref: Option<&str>,
    limit: Option<usize>,
) -> BrowseResult<RepoSearch> {
    validate_query(query)?;
    let limit = clamp_limit(limit);
    let repo = Repo::open(forge_dir, repo)?;
    let (git_ref, commit) = repo.resolve_ref_or_default(git_ref)?;
    let (files, files_more) = search_files(&repo, &commit, query, limit)?;
    let (matches, matches_more) = search_lines(&repo, &commit, query, limit)?;
    Ok(RepoSearch {
        repo: repo.name.clone(),
        git_ref,
        commit,
        query: query.to_string(),
        files,
        matches,
        truncated: files_more || matches_more,
    })
}

/// Search every hosted bare repo at its default branch, in repo-name order, until both lists hold `limit` rows.
///
/// Once a list is full, later repos are still probed for one more hit of that kind so `truncated` is only set when
/// more results really exist. A repo that fails is recorded in `repos_failed` and skipped, never failing the search.
pub fn search_all(forge_dir: &Path, query: &str, limit: Option<usize>) -> BrowseResult<GlobalSearch> {
    validate_query(query)?;
    let limit = clamp_limit(limit);
    let repos = list_bare_repos(forge_dir).map_err(|e| BrowseError::Git(e.to_string()))?;
    let mut out = GlobalSearch {
        query: query.to_string(),
        files: Vec::new(),
        matches: Vec::new(),
        truncated: false,
        repos_searched: 0,
        repos_failed: Vec::new(),
    };
    let (mut files_more, mut matches_more) = (false, false);
    for bare in repos {
        if files_more && matches_more {
            break;
        }
        let opened = Repo::open(forge_dir, &bare.name)
            .and_then(|r| r.resolve_full_ref_commit(&bare.default_ref).map(|c| (r, c)));
        let (repo, commit) = match opened {
            Ok(found) => found,
            // Empty repos have no default branch commit yet: nothing to search.
            Err(BrowseError::NotFound(_)) => continue,
            Err(e) => {
                out.repos_failed.push(RepoFailure {
                    repo: bare.name,
                    error: e.to_string(),
                });
                continue;
            }
        };
        // A list with no room left is searched with limit 0: it returns no rows, only whether another hit exists.
        let files = (!files_more)
            .then(|| search_files(&repo, &commit, query, limit.saturating_sub(out.files.len())))
            .transpose();
        let matches = (!matches_more)
            .then(|| search_lines(&repo, &commit, query, limit.saturating_sub(out.matches.len())))
            .transpose();
        let (files, matches) = match (files, matches) {
            (Ok(f), Ok(m)) => (f, m),
            (Err(e), _) | (_, Err(e)) => {
                out.repos_failed.push(RepoFailure {
                    repo: bare.name,
                    error: e.to_string(),
                });
                continue;
            }
        };
        out.repos_searched = out.repos_searched.saturating_add(1);
        if let Some((rows, more)) = files {
            files_more |= more;
            out.files.extend(rows);
        }
        if let Some((rows, more)) = matches {
            matches_more |= more;
            out.matches.extend(rows);
        }
    }
    out.truncated = files_more || matches_more;
    Ok(out)
}

/// Paths at `commit` containing `query` (case-insensitive), at most `limit`; `true` when more exist. With `limit`
/// 0 it returns no rows and only reports whether any hit exists.
fn search_files(repo: &Repo, commit: &str, query: &str, limit: usize) -> BrowseResult<(Vec<FileHit>, bool)> {
    let needle = query.to_lowercase();
    let args = ["ls-tree", "-r", "-z", "--name-only", "--end-of-options", commit];
    let mut files = Vec::new();
    let full = stream(repo, &args, |out| {
        let Some(raw) = read_field(out, b'\0', MAX_PATH_BYTES)? else {
            return Ok(Step::Done);
        };
        let path = String::from_utf8_lossy(&raw).into_owned();
        if !path.to_lowercase().contains(&needle) {
            return Ok(Step::Next);
        }
        if files.len() >= limit {
            return Ok(Step::Full);
        }
        files.push(FileHit {
            repo: repo.name.clone(),
            path,
        });
        Ok(Step::Next)
    })?;
    Ok((files, full))
}

/// Lines of text files at `commit` containing `query` literally (case-insensitive), at most `limit`; `true` when
/// more exist. With `limit` 0 it returns no rows and only reports whether any hit exists.
fn search_lines(repo: &Repo, commit: &str, query: &str, limit: usize) -> BrowseResult<(Vec<LineMatch>, bool)> {
    // `<commit>:<path>\0<line>\0<text>\n` per match with `-z`; `-I` skips binary files.
    let args = [
        "grep",
        "-z",
        "-n",
        "-I",
        "-F",
        "-i",
        "--no-color",
        "--no-recurse-submodules",
        "-e",
        query,
        commit,
        "--",
    ];
    let prefix = format!("{commit}:");
    let mut matches = Vec::new();
    let full = stream(repo, &args, |out| {
        let Some(name) = read_field(out, b'\0', MAX_PATH_BYTES.saturating_add(prefix.len()))? else {
            return Ok(Step::Done);
        };
        let line = read_field(out, b'\0', 32)?.unwrap_or_default();
        let text = read_field(out, b'\n', MAX_LINE_BYTES)?.unwrap_or_default();
        // git always prints a 1-based line number; a record without one is malformed and skipped, not shown as 0.
        let Some(line) = parse_line_number(&line) else {
            return Ok(Step::Next);
        };
        if matches.len() >= limit {
            return Ok(Step::Full);
        }
        let name = String::from_utf8_lossy(&name);
        matches.push(LineMatch {
            repo: repo.name.clone(),
            path: name.strip_prefix(&prefix).unwrap_or(&name).to_string(),
            line,
            text: String::from_utf8_lossy(&text).into_owned(),
        });
        Ok(Step::Next)
    })?;
    Ok((matches, full))
}

/// A 1-based line number from `git grep -n`, or `None` when the field isn't one.
fn parse_line_number(raw: &[u8]) -> Option<u64> {
    std::str::from_utf8(raw)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
}

enum Step {
    /// Keep reading records.
    Next,
    /// git's output is exhausted.
    Done,
    /// The limit is reached and another hit exists: stop and kill git.
    Full,
}

/// Run git and feed its stdout to `next` record by record until it reports `Done` or `Full`. Returns `true` when
/// stopped by `Full`. Exit status 1 is "no match" for `git grep` and is not an error.
fn stream(
    repo: &Repo,
    args: &[&str],
    mut next: impl FnMut(&mut BufReader<ChildStdout>) -> std::io::Result<Step>,
) -> BrowseResult<bool> {
    let spawn_err = |e: std::io::Error| BrowseError::Git(format!("spawning git: {e}"));
    let mut child = repo
        .command(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_err)?;
    // Drain stderr on its own thread so git can't block on a full stderr pipe while we read stdout.
    let stderr = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(err) = stderr {
            drop(err.take(MAX_STDERR_BYTES).read_to_end(&mut buf));
        }
        buf
    });
    let mut full = false;
    let mut read_res = Ok(());
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        loop {
            match next(&mut reader) {
                Ok(Step::Next) => {}
                Ok(Step::Done) => break,
                Ok(Step::Full) => {
                    full = true;
                    break;
                }
                Err(e) => {
                    read_res = Err(e);
                    break;
                }
            }
        }
    }
    if full || read_res.is_err() {
        // Ignore the result: git may already have exited on its own.
        drop(child.kill());
    }
    let status = child.wait().map_err(spawn_err)?;
    let stderr = stderr_reader.join().unwrap_or_default();
    read_res.map_err(|e| BrowseError::Git(format!("reading git output: {e}")))?;
    if !full && !status.success() && status.code() != Some(1) {
        return Err(repo.git_failed(args, &stderr));
    }
    Ok(full)
}

/// Read up to (and consume) the next `delim`, keeping at most `max` bytes. `None` at end of input.
fn read_field(reader: &mut impl BufRead, delim: u8, max: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut any = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(any.then_some(out));
        }
        any = true;
        let (chunk, used, done) = match buf.iter().position(|&b| b == delim) {
            Some(i) => (buf.get(..i).unwrap_or_default(), i.saturating_add(1), true),
            None => (buf, buf.len(), false),
        };
        let room = max.saturating_sub(out.len());
        out.extend_from_slice(chunk.get(..room.min(chunk.len())).unwrap_or_default());
        reader.consume(used);
        if done {
            // Never leave a cut multi-byte char at the end of a truncated field.
            if let Err(e) = std::str::from_utf8(&out) {
                if e.error_len().is_none() {
                    out.truncate(e.valid_up_to());
                }
            }
            return Ok(Some(out));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let st = Command::new("git").current_dir(dir).args(args).status()?;
        anyhow::ensure!(st.success(), "git {args:?} failed");
        Ok(())
    }

    /// Forge with `alpha` (main + `feat`), `beta` (main) and an empty `empty` repo.
    fn fixture(tag: &str) -> Result<(PathBuf, PathBuf)> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("anvil-search-{tag}-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let forge = base.join("forge");
        std::fs::create_dir_all(&forge)?;
        git(&forge, &["init", "-q", "--bare", "-b", "main", "empty.git"])?;
        for (name, files) in [
            (
                "alpha",
                &[
                    (
                        "src/Widget.rs",
                        "fn widget() {}\n// TODO: Needle here\nlet x = 1;\nneedle again\n",
                    ),
                    ("weird:name.txt", "a needle in a colon path\n"),
                    ("bin.dat", "needle\0binary"),
                    ("README.md", "# Alpha\n"),
                ][..],
            ),
            (
                "beta",
                &[("needle.txt", "nothing\n"), ("lib.rs", "-e --help NEEDLE\n")][..],
            ),
        ] {
            let work = base.join(format!("work-{name}"));
            std::fs::create_dir_all(work.join("src"))?;
            git(&forge, &["init", "-q", "--bare", "-b", "main", &format!("{name}.git")])?;
            git(&work, &["init", "-q", "-b", "main"])?;
            git(&work, &["config", "user.name", "t"])?;
            git(&work, &["config", "user.email", "t@local"])?;
            for (path, body) in files {
                std::fs::write(work.join(path), body)?;
            }
            git(&work, &["add", "."])?;
            git(&work, &["commit", "-q", "-m", "init"])?;
            let origin = forge.join(format!("{name}.git"));
            git(&work, &["push", "-q", &origin.to_string_lossy(), "main"])?;
            if name == "alpha" {
                git(&work, &["checkout", "-q", "-b", "feat"])?;
                std::fs::write(work.join("feat_only.rs"), "needle on feat\n")?;
                git(&work, &["add", "."])?;
                git(&work, &["commit", "-q", "-m", "feat"])?;
                git(&work, &["push", "-q", &origin.to_string_lossy(), "feat"])?;
            }
        }
        Ok((base, forge))
    }

    #[test]
    fn repo_search_finds_files_and_lines_case_insensitively() -> Result<()> {
        let (base, forge) = fixture("repo")?;
        let r = search_repo(&forge, "alpha", "NEEDLE", None, None)?;
        assert_eq!(r.git_ref, "main");
        assert_eq!(r.commit.len(), 40);
        assert!(r.files.is_empty(), "{:?}", r.files);
        let got: Vec<(&str, u64, &str)> = r
            .matches
            .iter()
            .map(|m| (m.path.as_str(), m.line, m.text.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("src/Widget.rs", 2, "// TODO: Needle here"),
                ("src/Widget.rs", 4, "needle again"),
                ("weird:name.txt", 1, "a needle in a colon path"),
            ],
            "binary files are skipped and colon paths survive"
        );
        assert!(!r.truncated);

        let w = search_repo(&forge, "alpha", "widget", None, None)?;
        assert_eq!(w.files.first().map(|f| f.path.as_str()), Some("src/Widget.rs"));
        assert_eq!(w.matches.len(), 1);

        let feat = search_repo(&forge, "alpha", "feat_only", Some("feat"), None)?;
        assert_eq!(feat.git_ref, "feat");
        assert_eq!(feat.files.len(), 1);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn query_is_literal_and_never_an_option() -> Result<()> {
        let (base, forge) = fixture("literal")?;
        let r = search_repo(&forge, "beta", "-e --help", None, None)?;
        assert_eq!(r.matches.len(), 1);
        assert_eq!(r.matches.first().map(|m| m.line), Some(1));
        let regex = search_repo(&forge, "beta", "n.edle", None, None)?;
        assert!(
            regex.matches.is_empty() && regex.files.is_empty(),
            "regex metachars are literal"
        );
        let none = search_repo(&forge, "beta", "$(touch /tmp/pwned)", None, None)?;
        assert_eq!(none.matches, Vec::<LineMatch>::new());
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn limit_truncates_and_reports_it() -> Result<()> {
        let (base, forge) = fixture("limit")?;
        let r = search_repo(&forge, "alpha", "needle", None, Some(2))?;
        assert_eq!(r.matches.len(), 2);
        assert!(r.truncated);
        let exact = search_repo(&forge, "alpha", "needle", None, Some(3))?;
        assert_eq!(exact.matches.len(), 3);
        assert!(!exact.truncated, "exactly `limit` hits is not truncated");
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn bad_input_is_rejected_with_typed_errors() -> Result<()> {
        let (base, forge) = fixture("errors")?;
        for q in ["", "   ", "a\nb", "a\0b"] {
            assert!(matches!(
                search_repo(&forge, "alpha", q, None, None),
                Err(BrowseError::Invalid(_))
            ));
        }
        let long = "x".repeat(MAX_QUERY_BYTES.saturating_add(1));
        assert!(matches!(search_all(&forge, &long, None), Err(BrowseError::Invalid(_))));
        for r in ["--output=/tmp/x", "a..b", "HEAD:secret"] {
            assert!(matches!(
                search_repo(&forge, "alpha", "x", Some(r), None),
                Err(BrowseError::Invalid(_))
            ));
        }
        assert!(matches!(
            search_repo(&forge, "alpha", "x", Some("nope"), None),
            Err(BrowseError::NotFound(_))
        ));
        assert!(matches!(
            search_repo(&forge, "missing", "x", None, None),
            Err(BrowseError::NotFound(_))
        ));
        assert!(matches!(
            search_repo(&forge, "../alpha", "x", None, None),
            Err(BrowseError::Invalid(_))
        ));
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn global_search_spans_repos_and_skips_empty_ones() -> Result<()> {
        let (base, forge) = fixture("global")?;
        let g = search_all(&forge, "needle", None)?;
        assert_eq!(g.repos_searched, 2);
        let files: Vec<(&str, &str)> = g.files.iter().map(|f| (f.repo.as_str(), f.path.as_str())).collect();
        assert_eq!(files, vec![("beta", "needle.txt")]);
        let repos: Vec<&str> = g.matches.iter().map(|m| m.repo.as_str()).collect();
        assert_eq!(repos, vec!["alpha", "alpha", "alpha", "beta"]);
        assert!(
            !g.matches.iter().any(|m| m.path == "feat_only.rs"),
            "only default branches"
        );

        let capped = search_all(&forge, "needle", Some(1))?;
        assert_eq!(capped.matches.len(), 1);
        assert_eq!(capped.files.len(), 1);
        assert!(capped.truncated);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn global_truncated_is_set_only_when_a_later_repo_has_more() -> Result<()> {
        let (base, forge) = fixture("global-truncated")?;
        // alpha fills `matches` exactly at 3; beta's NEEDLE line is a fourth hit that must flag truncation.
        let full = search_all(&forge, "needle", Some(3))?;
        assert_eq!(full.matches.len(), 3);
        assert!(full.matches.iter().all(|m| m.repo == "alpha"));
        assert_eq!(full.files.len(), 1, "beta is still searched for files");
        assert!(full.truncated, "beta has a fourth content hit");

        // Every hit fits: nothing is left over, so not truncated.
        let exact = search_all(&forge, "needle", Some(4))?;
        assert_eq!((exact.matches.len(), exact.files.len()), (4, 1));
        assert!(!exact.truncated);

        // Both lists full after alpha but no later repo has more hits: not truncated.
        let widget = search_all(&forge, "widget", Some(1))?;
        assert_eq!((widget.files.len(), widget.matches.len()), (1, 1));
        assert!(!widget.truncated);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn global_search_skips_and_reports_a_failing_repo() -> Result<()> {
        let (base, forge) = fixture("global-failing")?;
        // `corrupt` has a valid default-branch commit whose root tree object is gone, so git fails on it.
        let corrupt = forge.join("corrupt.git");
        git(&forge, &["init", "-q", "--bare", "-b", "main", "corrupt.git"])?;
        git(
            &base.join("work-beta"),
            &["push", "-q", &corrupt.to_string_lossy(), "main"],
        )?;
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(&corrupt)
            .args(["rev-parse", "main^{tree}"])
            .output()?;
        let tree = String::from_utf8(out.stdout)?.trim().to_string();
        let (dir, file) = tree.split_at(2);
        std::fs::remove_file(corrupt.join("objects").join(dir).join(file))?;

        let g = search_all(&forge, "needle", None)?;
        assert_eq!(g.repos_searched, 2);
        let failed: Vec<&str> = g.repos_failed.iter().map(|f| f.repo.as_str()).collect();
        assert_eq!(failed, vec!["corrupt"]);
        let repos: Vec<&str> = g.matches.iter().map(|m| m.repo.as_str()).collect();
        assert_eq!(
            repos,
            vec!["alpha", "alpha", "alpha", "beta"],
            "other repos still return results"
        );
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn line_numbers_must_be_positive_integers() {
        assert_eq!(parse_line_number(b"12"), Some(12));
        assert_eq!(parse_line_number(b" 3 "), Some(3));
        for bad in [&b""[..], b"0", b"-1", b"x", b"\xff"] {
            assert_eq!(parse_line_number(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn read_field_caps_length_on_a_char_boundary() -> Result<()> {
        let mut r = std::io::Cursor::new("ééé\nnext\n".as_bytes());
        assert_eq!(read_field(&mut r, b'\n', 3)?, Some("é".as_bytes().to_vec()));
        assert_eq!(read_field(&mut r, b'\n', 100)?, Some(b"next".to_vec()));
        assert_eq!(read_field(&mut r, b'\n', 100)?, None);
        Ok(())
    }

    fn rev_parse(bare: &Path, rev: &str) -> Result<String> {
        let out = Command::new("git")
            .args(["--git-dir", &bare.to_string_lossy(), "rev-parse", rev])
            .output()?;
        anyhow::ensure!(out.status.success(), "git rev-parse {rev} failed");
        Ok(String::from_utf8(out.stdout)?.trim().to_string())
    }

    fn seed_ambiguous_tag_repo(root: &Path) -> Result<(PathBuf, PathBuf)> {
        let forge = root.join("forge");
        let work = root.join("work");
        std::fs::create_dir_all(&forge)?;
        std::fs::create_dir_all(&work)?;

        let bare = forge.join("tagged.git");
        git(&forge, &["init", "-q", "--bare", "-b", "release", "tagged.git"])?;
        git(&work, &["init", "-q", "-b", "release"])?;
        git(&work, &["config", "user.name", "t"])?;
        git(&work, &["config", "user.email", "t@local"])?;

        // Commit A: tagged as `refs/tags/release`.
        std::fs::write(work.join("tag_only.txt"), "divergent_marker from tag\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-q", "-m", "tag commit"])?;
        git(&work, &["tag", "release"])?;

        // Commit B: divergent commit on `refs/heads/release` replacing the tag commit's file.
        std::fs::remove_file(work.join("tag_only.txt"))?;
        std::fs::write(work.join("branch_only.txt"), "divergent_marker from branch\n")?;
        git(&work, &["add", "-A"])?;
        git(&work, &["commit", "-q", "-m", "branch commit"])?;
        git(&work, &["push", "-q", &bare.to_string_lossy(), "refs/heads/release"])?;
        git(&work, &["push", "-q", &bare.to_string_lossy(), "refs/tags/release"])?;
        Ok((forge, bare))
    }

    #[test]
    fn global_search_resolves_default_branch_when_tag_shares_name() -> Result<()> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("anvil-search-ambig-tag-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let (forge, bare) = seed_ambiguous_tag_repo(&root)?;

        // Confirm Git resolves the ambiguous short name `release` to the tag, not the branch.
        let tag_sha = rev_parse(&bare, "refs/tags/release")?;
        let bare_sha = rev_parse(&bare, "release")?;
        let branch_sha = rev_parse(&bare, "refs/heads/release")?;
        assert_eq!(bare_sha, tag_sha);
        assert_ne!(branch_sha, tag_sha);

        let g = search_all(&forge, "divergent_marker", None)?;
        assert_eq!(g.repos_searched, 1);
        assert_eq!(g.repos_failed, Vec::<RepoFailure>::new());
        let got: Vec<(&str, &str)> = g.matches.iter().map(|m| (m.path.as_str(), m.text.as_str())).collect();
        assert_eq!(got, vec![("branch_only.txt", "divergent_marker from branch")]);

        let tag_probe = search_all(&forge, "tag_only", None)?;
        assert!(tag_probe.files.is_empty() && tag_probe.matches.is_empty());

        let branch_probe = search_all(&forge, "branch_only", None)?;
        let files: Vec<(&str, &str)> = branch_probe
            .files
            .iter()
            .map(|f| (f.repo.as_str(), f.path.as_str()))
            .collect();
        assert_eq!(files, vec![("tagged", "branch_only.txt")]);

        // Single-repo search with no explicit ref returns Git's unambiguous `heads/release`, and
        // explicitly passing that advertised default resolves to the exact same branch commit.
        let single = search_repo(&forge, "tagged", "divergent_marker", None, None)?;
        assert_eq!(single.git_ref, "heads/release");
        assert_eq!(single.commit, branch_sha);
        assert_eq!(single.matches.first().map(|m| m.path.as_str()), Some("branch_only.txt"));

        let round_trip = search_repo(&forge, "tagged", "divergent_marker", Some(&single.git_ref), None)?;
        assert_eq!(round_trip.commit, single.commit);
        assert_eq!(round_trip.matches, single.matches);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn global_search_preserves_tag_head_namespace_over_divergent_branch() -> Result<()> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("anvil-search-head-tag-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let (forge, bare) = seed_ambiguous_tag_repo(&root)?;
        git(&bare, &["symbolic-ref", "HEAD", "refs/tags/release"])?;

        let head_sha = rev_parse(&bare, "HEAD")?;
        let tag_sha = rev_parse(&bare, "refs/tags/release")?;
        let branch_sha = rev_parse(&bare, "refs/heads/release")?;
        assert_eq!(head_sha, tag_sha);
        assert_ne!(head_sha, branch_sha);

        let g = search_all(&forge, "divergent_marker", None)?;
        assert_eq!(g.repos_searched, 1);
        assert_eq!(g.repos_failed, Vec::<RepoFailure>::new());
        let got: Vec<(&str, &str)> = g.matches.iter().map(|m| (m.path.as_str(), m.text.as_str())).collect();
        assert_eq!(got, vec![("tag_only.txt", "divergent_marker from tag")]);

        let tag_probe = search_all(&forge, "tag_only", None)?;
        assert_eq!(tag_probe.files.first().map(|f| f.path.as_str()), Some("tag_only.txt"));
        let branch_probe = search_all(&forge, "branch_only", None)?;
        assert!(branch_probe.files.is_empty() && branch_probe.matches.is_empty());

        let single = search_repo(&forge, "tagged", "divergent_marker", None, None)?;
        assert_eq!(single.git_ref, "tags/release");
        assert_eq!(single.commit, tag_sha);
        assert_eq!(single.matches.first().map(|m| m.path.as_str()), Some("tag_only.txt"));

        let round_trip = search_repo(&forge, "tagged", "divergent_marker", Some(&single.git_ref), None)?;
        assert_eq!(round_trip.commit, single.commit);
        assert_eq!(round_trip.matches, single.matches);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn global_search_preserves_custom_head_ref_namespace() -> Result<()> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("anvil-search-head-custom-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let (forge, bare) = seed_ambiguous_tag_repo(&root)?;
        let tag_sha = rev_parse(&bare, "refs/tags/release")?;
        let branch_sha = rev_parse(&bare, "refs/heads/release")?;
        git(&bare, &["update-ref", "refs/custom/release", &tag_sha])?;
        git(&bare, &["symbolic-ref", "HEAD", "refs/custom/release"])?;

        let g = search_all(&forge, "divergent_marker", None)?;
        assert_eq!(g.repos_searched, 1);
        assert_eq!(g.repos_failed, Vec::<RepoFailure>::new());
        let got: Vec<(&str, &str)> = g.matches.iter().map(|m| (m.path.as_str(), m.text.as_str())).collect();
        assert_eq!(got, vec![("tag_only.txt", "divergent_marker from tag")]);

        let single = search_repo(&forge, "tagged", "divergent_marker", None, None)?;
        assert_eq!(single.git_ref, "custom/release");
        assert_eq!(single.commit, tag_sha);
        let round_trip = search_repo(&forge, "tagged", "divergent_marker", Some(&single.git_ref), None)?;
        assert_eq!(round_trip.commit, tag_sha);

        // Adding a colliding branch `refs/heads/custom/release` forces the full refname.
        git(&bare, &["update-ref", "refs/heads/custom/release", &branch_sha])?;
        let disambig = search_repo(&forge, "tagged", "divergent_marker", None, None)?;
        assert_eq!(disambig.git_ref, "refs/custom/release");
        assert_eq!(disambig.commit, tag_sha);
        let round_trip = search_repo(&forge, "tagged", "divergent_marker", Some(&disambig.git_ref), None)?;
        assert_eq!(round_trip.commit, tag_sha);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn unborn_default_ref_never_falls_back_to_nested_refs_heads_branch() -> Result<()> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("anvil-search-unborn-nested-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let (forge, bare) = seed_ambiguous_tag_repo(&root)?;
        let branch_sha = rev_parse(&bare, "refs/heads/release")?;

        // Point HEAD at an unborn ref `refs/heads/missing` while an unrelated branch
        // `refs/heads/refs/heads/missing` exists. Git rejects `HEAD`, and `rev-parse
        // refs/heads/missing` would fall back to `refs/heads/refs/heads/missing`.
        git(&bare, &["update-ref", "refs/heads/refs/heads/missing", &branch_sha])?;
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/missing"])?;
        assert!(rev_parse(&bare, "HEAD").is_err(), "git must reject unborn HEAD");
        assert_eq!(
            rev_parse(&bare, "refs/heads/missing")?,
            branch_sha,
            "confirm git rev-parse falls back on missing full refname"
        );

        let g = search_all(&forge, "divergent_marker", None)?;
        assert_eq!(g.repos_searched, 0);
        assert_eq!(g.repos_failed, Vec::<RepoFailure>::new());
        assert!(g.files.is_empty() && g.matches.is_empty());

        assert!(matches!(
            search_repo(&forge, "tagged", "divergent_marker", None, None),
            Err(BrowseError::NotFound(_))
        ));

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn sha_shaped_default_branch_round_trips_in_search_repo() -> Result<()> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("anvil-search-sha-branch-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let (forge, bare) = seed_ambiguous_tag_repo(&root)?;
        let tag_sha = rev_parse(&bare, "refs/tags/release")?;
        let branch_sha = rev_parse(&bare, "refs/heads/release")?;
        assert_ne!(tag_sha, branch_sha);

        // Name a branch after the 40-char hex SHA `tag_sha`, pointing at `branch_sha`.
        let sha_ref = format!("refs/heads/{tag_sha}");
        git(&bare, &["update-ref", &sha_ref, &branch_sha])?;
        git(&bare, &["symbolic-ref", "HEAD", &sha_ref])?;

        let default_search = search_repo(&forge, "tagged", "divergent_marker", None, None)?;
        assert_eq!(default_search.git_ref, format!("heads/{tag_sha}"));
        assert_eq!(default_search.commit, branch_sha);
        assert_eq!(
            default_search.matches.first().map(|m| m.path.as_str()),
            Some("branch_only.txt")
        );

        let round_trip = search_repo(
            &forge,
            "tagged",
            "divergent_marker",
            Some(&default_search.git_ref),
            None,
        )?;
        assert_eq!(round_trip.commit, branch_sha);
        assert_eq!(round_trip.matches, default_search.matches);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
