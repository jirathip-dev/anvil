//! Code stats for one commit of a bare repo: language breakdown, prod/test/docs/config LOC (inline Rust
//! `#[cfg(test)]` items count as test), largest files, 14-day churn hotspots and committed Gatekeeper baselines.
//!
//! Everything here is a pure function of the commit, so callers cache it per `(repo, sha)` (see
//! [`crate::AnvilService::repo_stats`]). The hotspot window ends at the commit's own committer time, not "now", so
//! a cached result never goes stale.

mod classify;

use crate::browse::{is_binary, BrowseError, BrowseResult, Repo};
use crate::model::CheckRun;
use classify::Category;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;

/// Bumped whenever the computed shape or rules change, so older cached rows are recomputed.
pub(crate) const STATS_VERSION: u32 = 1;
/// Files larger than this are assumed generated and skipped (counted in `skipped_files`).
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Length of the `largest_files` and `hotspots_14d` lists.
const TOP_N: usize = 10;
const HOTSPOT_WINDOW_SECS: i64 = 14 * 24 * 60 * 60;
/// Commits touching more files than this are sweeps (renames, formatting) and ignored for hotspots.
const MAX_HOTSPOT_COMMIT_FILES: usize = 40;
const RATCHET_ROOT: &str = "ci/";
const BASELINE_DIR: &str = ".gatekeeper/baseline/";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LocSummary {
    pub prod_loc: u64,
    pub test_loc: u64,
    pub docs_loc: u64,
    pub config_loc: u64,
    pub total_loc: u64,
    /// `test_loc / (prod_loc + test_loc)` as a percentage with one decimal; docs and config are left out.
    pub test_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LanguageStat {
    pub language: String,
    pub files: u64,
    /// Non-blank lines.
    pub loc: u64,
    pub bytes: u64,
    pub loc_pct: f64,
    pub bytes_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileLoc {
    pub path: String,
    pub language: String,
    pub loc: u64,
    pub prod_loc: u64,
    pub test_loc: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hotspot {
    pub path: String,
    /// Commits in the window that touched the file.
    pub commits: u64,
    pub last_commit_time: i64,
}

/// The newest file of a ratchet directory such as `ci/ratchet/duplication.d/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ratchet {
    /// Directory name without `.d`, e.g. `duplication` or `ratio`.
    pub name: String,
    pub path: String,
    pub ceiling: Option<f64>,
    /// Every top-level `key = value` pair of the file.
    pub values: BTreeMap<String, Value>,
}

/// A `.gatekeeper/baseline/*.txt` allow-list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    /// File stem, e.g. `rust-complexity` or `rust-dead-code`.
    pub name: String,
    pub path: String,
    pub count: u64,
    pub entries: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GatekeeperBaselines {
    pub ratchets: Vec<Ratchet>,
    pub baselines: Vec<Baseline>,
}

/// Stats for one commit; cacheable forever.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoStats {
    pub version: u32,
    pub commit: String,
    pub commit_time: i64,
    /// Files counted.
    pub files: u64,
    /// Candidate files skipped as binary or larger than 1 MiB.
    pub skipped_files: u64,
    pub loc: LocSummary,
    pub languages: Vec<LanguageStat>,
    pub largest_files: Vec<FileLoc>,
    pub hotspots_14d: Vec<Hotspot>,
    pub gatekeeper: GatekeeperBaselines,
}

/// Overall state and counts of the check runs recorded on the stats commit (read live, never cached).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChecksSummary {
    /// `fail` if any run failed, else `pending` if any is unfinished, else `pass` (skipped runs don't block it);
    /// `none` without runs.
    pub state: String,
    pub total: u64,
    pub passed: u64,
    pub failed: u64,
    /// Runs that finished without a verdict (`skipped`, `neutral`).
    pub skipped: u64,
    pub pending: u64,
    pub runs: Vec<CheckRun>,
}

impl ChecksSummary {
    pub(crate) fn from_runs(runs: Vec<CheckRun>) -> Self {
        let count = |states: &[&str]| len_u64(runs.iter().filter(|r| states.contains(&r.state.as_str())).count());
        let passed = count(&["pass", "success"]);
        let failed = count(&["fail", "failure", "error", "cancelled", "canceled", "timed_out"]);
        let skipped = count(&["skipped", "neutral"]);
        let total = len_u64(runs.len());
        let pending = total
            .saturating_sub(passed)
            .saturating_sub(failed)
            .saturating_sub(skipped);
        let state = if total == 0 {
            "none"
        } else if failed > 0 {
            "fail"
        } else if pending > 0 {
            "pending"
        } else {
            "pass"
        };
        Self {
            state: state.to_string(),
            total,
            passed,
            failed,
            skipped,
            pending,
            runs,
        }
    }
}

/// `GET /api/v1/repos/{repo}/stats/{ref}`: cached [`RepoStats`] for the resolved commit plus its live checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsReport {
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// `true` when the stats came from the per-commit cache.
    pub cached: bool,
    /// Unix time the stats were computed.
    pub computed_at: i64,
    #[serde(flatten)]
    pub stats: RepoStats,
    pub checks: ChecksSummary,
}

/// Resolve `git_ref` (the repo's default branch when `None` or empty) to `(ref, commit sha)`.
pub(crate) fn resolve(forge_dir: &Path, repo: &str, git_ref: Option<&str>) -> BrowseResult<(String, String)> {
    let repo = Repo::open(forge_dir, repo)?;
    let git_ref = git_ref
        .map(|r| r.trim_matches('/'))
        .filter(|r| !r.is_empty())
        .map_or_else(|| repo.default_branch(), str::to_string);
    let commit = repo.resolve_commit(&git_ref)?;
    Ok((git_ref, commit))
}

/// Compute stats for the full commit id `commit` of `repo`.
pub(crate) fn compute(forge_dir: &Path, repo: &str, commit: &str) -> BrowseResult<RepoStats> {
    let repo = Repo::open(forge_dir, repo)?;
    let commit_time = repo
        .text(&["log", "-1", "--format=%ct", "--end-of-options", commit, "--"])?
        .trim()
        .parse()
        .unwrap_or(0);
    let tree = list_tree(&repo, commit)?;
    let (files, skipped_files) = measure_files(&repo, &tree)?;
    let present: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
    let hotspots_14d = hotspots(&repo, commit, commit_time, &present)?;
    let gatekeeper = gatekeeper(&repo, commit, &tree)?;
    Ok(RepoStats {
        version: STATS_VERSION,
        commit: commit.to_string(),
        commit_time,
        files: len_u64(files.len()),
        skipped_files,
        loc: loc_summary(&files),
        languages: languages(&files),
        largest_files: largest(&files),
        hotspots_14d,
        gatekeeper,
    })
}

fn len_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// `part / whole` as a percentage rounded to one decimal; `0.0` when `whole` is zero.
fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    let tenths = part.saturating_mul(2000) / whole;
    let rounded = tenths.saturating_add(1) / 2;
    f64::from(u32::try_from(rounded).unwrap_or(u32::MAX)) / 10.0
}

// ---------------------------------------------------------------------------------------------
// Tree and blobs
// ---------------------------------------------------------------------------------------------

struct TreeFile {
    path: String,
    sha: String,
    size: u64,
}

/// Every regular file (no symlinks or submodules) in `commit`.
fn list_tree(repo: &Repo, commit: &str) -> BrowseResult<Vec<TreeFile>> {
    let raw = repo.bytes(&["ls-tree", "-r", "-l", "-z", "--full-tree", "--end-of-options", commit])?;
    let mut out = Vec::new();
    for rec in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rec = String::from_utf8_lossy(rec);
        let Some((meta, path)) = rec.split_once('\t') else {
            continue;
        };
        let mut m = meta.split_whitespace();
        let (mode, kind, sha) = (m.next(), m.next(), m.next());
        if kind != Some("blob") || mode == Some("120000") {
            continue;
        }
        out.push(TreeFile {
            path: path.to_string(),
            sha: sha.unwrap_or_default().to_string(),
            size: m.next().and_then(|s| s.parse().ok()).unwrap_or(0),
        });
    }
    Ok(out)
}

/// Stream the blobs `shas` through one `git cat-file --batch`, calling `each(index, content)` in order.
fn read_blobs(repo: &Repo, shas: Vec<String>, each: &mut impl FnMut(usize, &[u8])) -> BrowseResult<()> {
    let io_err = |e: std::io::Error| BrowseError::Git(format!("git cat-file --batch: {e}"));
    let mut child = repo
        .command(&["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(io_err)?;
    let count = shas.len();
    let stdin = child.stdin.take();
    // Feed requests on a thread so a full stdout pipe can't deadlock us against git.
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        let Some(mut w) = stdin else { return Ok(()) };
        for sha in &shas {
            writeln!(w, "{sha}")?;
        }
        Ok(())
    });
    let read = child
        .stdout
        .take()
        .ok_or_else(|| BrowseError::Git("git cat-file --batch: no stdout".into()))
        .and_then(|stdout| read_batch(BufReader::new(stdout), count, each).map_err(io_err));
    if read.is_err() {
        // Unblocks the writer if git is still waiting on us.
        drop(child.kill());
    }
    let written = writer.join();
    drop(child.wait());
    read?;
    match written {
        Ok(result) => result.map_err(io_err),
        Err(_) => Err(BrowseError::Git("git cat-file --batch: writer thread panicked".into())),
    }
}

fn read_batch(mut out: impl BufRead, count: usize, each: &mut impl FnMut(usize, &[u8])) -> std::io::Result<()> {
    let bad = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidData, msg);
    let mut header = String::new();
    let mut buf = Vec::new();
    for idx in 0..count {
        header.clear();
        out.read_line(&mut header)?;
        let size = header
            .split_whitespace()
            .nth(2)
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| *s <= MAX_FILE_BYTES)
            .and_then(|s| usize::try_from(s).ok())
            .ok_or_else(|| bad(format!("unexpected header `{}`", header.trim())))?;
        buf.resize(size, 0);
        out.read_exact(&mut buf)?;
        let mut newline = [0u8; 1];
        out.read_exact(&mut newline)?;
        each(idx, &buf);
    }
    Ok(())
}

/// One counted file.
struct Measured {
    path: String,
    language: &'static str,
    category: Category,
    bytes: u64,
    prod_loc: u64,
    test_loc: u64,
}

impl Measured {
    fn loc(&self) -> u64 {
        self.prod_loc.saturating_add(self.test_loc)
    }
}

/// Read and classify every candidate file; returns the counted files and the number skipped.
fn measure_files(repo: &Repo, tree: &[TreeFile]) -> BrowseResult<(Vec<Measured>, u64)> {
    let mut skipped = 0u64;
    let mut wanted = Vec::new();
    for f in tree {
        if classify::is_excluded(&f.path)
            || (classify::language_by_name(&f.path).is_none() && !classify::needs_content(&f.path))
        {
            continue;
        }
        if f.size > MAX_FILE_BYTES {
            skipped = skipped.saturating_add(1);
            continue;
        }
        wanted.push(f);
    }
    let mut files = Vec::with_capacity(wanted.len());
    let shas = wanted.iter().map(|f| f.sha.clone()).collect();
    read_blobs(repo, shas, &mut |idx, bytes| {
        let Some(f) = wanted.get(idx) else { return };
        if is_binary(bytes) {
            skipped = skipped.saturating_add(1);
            return;
        }
        if let Some(m) = measure(&f.path, bytes) {
            files.push(m);
        }
    })?;
    Ok((files, skipped))
}

fn measure(path: &str, bytes: &[u8]) -> Option<Measured> {
    let text = String::from_utf8_lossy(bytes);
    let language = classify::language_by_name(path).or_else(|| classify::language_by_shebang(&text))?;
    let category = classify::category(path, language);
    let loc = classify::count_loc(&text);
    let (prod_loc, test_loc) = match category {
        Category::Test => (0, loc),
        Category::Prod if language == "Rust" => classify::split_rust(&text),
        _ => (loc, 0),
    };
    Some(Measured {
        path: path.to_string(),
        language,
        category,
        bytes: len_u64(bytes.len()),
        prod_loc,
        test_loc,
    })
}

// ---------------------------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------------------------

fn loc_summary(files: &[Measured]) -> LocSummary {
    let mut s = LocSummary::default();
    for f in files {
        let slot = match f.category {
            Category::Docs => &mut s.docs_loc,
            Category::Config => &mut s.config_loc,
            Category::Prod | Category::Test => {
                s.test_loc = s.test_loc.saturating_add(f.test_loc);
                &mut s.prod_loc
            }
        };
        *slot = slot.saturating_add(f.prod_loc);
    }
    s.total_loc = [s.prod_loc, s.test_loc, s.docs_loc, s.config_loc]
        .iter()
        .fold(0u64, |a, b| a.saturating_add(*b));
    s.test_pct = pct(s.test_loc, s.prod_loc.saturating_add(s.test_loc));
    s
}

fn languages(files: &[Measured]) -> Vec<LanguageStat> {
    let mut by_lang: HashMap<&str, (u64, u64, u64)> = HashMap::new();
    for f in files {
        let e = by_lang.entry(f.language).or_default();
        *e = (
            e.0.saturating_add(1),
            e.1.saturating_add(f.loc()),
            e.2.saturating_add(f.bytes),
        );
    }
    let total_loc = by_lang.values().fold(0u64, |a, v| a.saturating_add(v.1));
    let total_bytes = by_lang.values().fold(0u64, |a, v| a.saturating_add(v.2));
    let mut out: Vec<LanguageStat> = by_lang
        .into_iter()
        .map(|(language, (files, loc, bytes))| LanguageStat {
            language: language.to_string(),
            files,
            loc,
            bytes,
            loc_pct: pct(loc, total_loc),
            bytes_pct: pct(bytes, total_bytes),
        })
        .collect();
    out.sort_by(|a, b| b.loc.cmp(&a.loc).then_with(|| a.language.cmp(&b.language)));
    out
}

/// The `TOP_N` largest source (prod or test) files by LOC.
fn largest(files: &[Measured]) -> Vec<FileLoc> {
    let mut src: Vec<&Measured> = files
        .iter()
        .filter(|f| matches!(f.category, Category::Prod | Category::Test))
        .collect();
    src.sort_by(|a, b| b.loc().cmp(&a.loc()).then_with(|| a.path.cmp(&b.path)));
    src.into_iter()
        .take(TOP_N)
        .map(|f| FileLoc {
            path: f.path.clone(),
            language: f.language.to_string(),
            loc: f.loc(),
            prod_loc: f.prod_loc,
            test_loc: f.test_loc,
        })
        .collect()
}

/// Most-touched counted files in the 14 days up to `commit_time`, skipping sweeps and merge commits.
fn hotspots(repo: &Repo, commit: &str, commit_time: i64, present: &HashSet<&str>) -> BrowseResult<Vec<Hotspot>> {
    let since = format!("--max-age={}", commit_time.saturating_sub(HOTSPOT_WINDOW_SECS));
    let raw = repo.text(&[
        "-c",
        "core.quotePath=false",
        "log",
        "--no-merges",
        "--no-renames",
        &since,
        "--format=%x1e%ct",
        "--name-only",
        "--end-of-options",
        commit,
        "--",
    ])?;
    let mut counts: HashMap<&str, (u64, i64)> = HashMap::new();
    for rec in raw.split('\x1e') {
        let mut lines = rec.lines().filter(|l| !l.is_empty());
        let time: i64 = lines.next().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        let touched: Vec<&str> = lines.collect();
        if touched.is_empty() || touched.len() > MAX_HOTSPOT_COMMIT_FILES {
            continue;
        }
        for path in touched.into_iter().filter(|p| present.contains(p)) {
            let e = counts.entry(path).or_insert((0, time));
            *e = (e.0.saturating_add(1), e.1.max(time));
        }
    }
    let mut out: Vec<Hotspot> = counts
        .into_iter()
        .map(|(path, (commits, last_commit_time))| Hotspot {
            path: path.to_string(),
            commits,
            last_commit_time,
        })
        .collect();
    out.sort_by(|a, b| {
        b.commits
            .cmp(&a.commits)
            .then(b.last_commit_time.cmp(&a.last_commit_time))
            .then_with(|| a.path.cmp(&b.path))
    });
    out.truncate(TOP_N);
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Gatekeeper baselines
// ---------------------------------------------------------------------------------------------

fn read_text(repo: &Repo, commit: &str, path: &str) -> BrowseResult<String> {
    let spec = format!("{commit}:{path}");
    Ok(String::from_utf8_lossy(&repo.bytes(&["cat-file", "blob", &spec])?).into_owned())
}

/// The newest `.toml` of every `ci/**/<name>.d/` ratchet directory, plus every `.gatekeeper/baseline/*.txt`.
fn gatekeeper(repo: &Repo, commit: &str, tree: &[TreeFile]) -> BrowseResult<GatekeeperBaselines> {
    let mut newest: BTreeMap<&str, &str> = BTreeMap::new();
    let mut baselines = Vec::new();
    for path in tree.iter().map(|f| f.path.as_str()) {
        if let Some((dir, file)) = path.strip_prefix(RATCHET_ROOT).and_then(|_| path.rsplit_once('/')) {
            let ext = |p: &str, want: &str| Path::new(p).extension().is_some_and(|e| e.eq_ignore_ascii_case(want));
            if ext(dir, "d") && ext(file, "toml") {
                let slot = newest.entry(dir).or_insert(path);
                if ratchet_key(path) > ratchet_key(slot) {
                    *slot = path;
                }
            }
        }
        let Some(name) = path.strip_prefix(BASELINE_DIR).and_then(|n| n.strip_suffix(".txt")) else {
            continue;
        };
        if name.contains('/') {
            continue;
        }
        let entries: Vec<String> = read_text(repo, commit, path)?
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_string)
            .collect();
        baselines.push(Baseline {
            name: name.to_string(),
            path: path.to_string(),
            count: len_u64(entries.len()),
            entries,
        });
    }
    let names = ratchet_names(newest.keys().copied());
    let mut ratchets = Vec::new();
    for ((_, path), name) in newest.into_iter().zip(names) {
        let values = parse_kv(&read_text(repo, commit, path)?);
        ratchets.push(Ratchet {
            name,
            path: path.to_string(),
            ceiling: values.get("ceiling").and_then(Value::as_f64),
            values,
        });
    }
    Ok(GatekeeperBaselines { ratchets, baselines })
}

/// Ordering key for a ratchet file `<YYYY-MM-DD>-<n>.toml`: the date, then `n` as a number, so `…-10` sorts after
/// `…-9`. Names without a numeric suffix fall back to text order of the stem; the full path breaks ties.
fn ratchet_key(path: &str) -> (&str, Option<u64>, &str) {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    match stem
        .rsplit_once('-')
        .and_then(|(date, n)| n.parse::<u64>().ok().map(|n| (date, n)))
    {
        Some((date, n)) => (date, Some(n), path),
        None => (stem, None, path),
    }
}

/// Display names for ratchet directories (paths under `ci/` ending in `.d`): the directory name without `.d`, or,
/// when several directories share that name (`ci/a/ratio.d`, `ci/b/ratio.d`), the path below `ci/` without `.d` so
/// every name stays unique.
fn ratchet_names<'a>(dirs: impl Iterator<Item = &'a str> + Clone) -> Vec<String> {
    // `.d` is matched case-insensitively upstream, so drop the two bytes rather than a literal suffix.
    let strip = |p: &'a str| {
        let p = p.strip_prefix(RATCHET_ROOT).unwrap_or(p);
        p.len().checked_sub(2).and_then(|n| p.get(..n)).unwrap_or(p)
    };
    let short = |p: &'a str| {
        let s = strip(p);
        s.rsplit('/').next().unwrap_or(s)
    };
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for d in dirs.clone() {
        let n = seen.entry(short(d)).or_default();
        *n = n.saturating_add(1);
    }
    dirs.map(|d| {
        let name = if seen.get(short(d)).copied().unwrap_or(0) > 1 {
            strip(d)
        } else {
            short(d)
        };
        name.to_string()
    })
    .collect()
}

/// Top-level `key = value` pairs of a flat TOML file: numbers, booleans and strings; anything else verbatim.
fn parse_kv(text: &str) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            break;
        }
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let (key, raw) = (key.trim(), raw.split(" #").next().unwrap_or_default().trim());
        if key.is_empty() || key.starts_with('#') {
            continue;
        }
        let value = if let Ok(n) = raw.parse::<i64>() {
            Value::from(n)
        } else if let Some(n) = raw.parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
            Value::Number(n)
        } else if let Ok(b) = raw.parse::<bool>() {
            Value::Bool(b)
        } else {
            Value::String(raw.trim_matches('"').to_string())
        };
        out.insert(key.to_string(), value);
    }
    out
}

#[cfg(test)]
mod tests;
