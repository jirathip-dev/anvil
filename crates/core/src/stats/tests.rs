use super::*;
use anyhow::Result;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(0);
const DAY: i64 = 24 * 60 * 60;
/// 2026-01-01T00:00:00Z.
const T0: i64 = 1_767_225_600;

fn temp_base(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("anvil-stats-{tag}-{}-{n}", std::process::id()));
    drop(std::fs::remove_dir_all(&base));
    base
}

fn git_at(dir: &Path, time: i64, args: &[&str]) -> Result<()> {
    let date = format!("@{time} +0000");
    let st = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .status()?;
    anyhow::ensure!(st.success(), "git {args:?} failed");
    Ok(())
}

fn write(work: &Path, path: &str, content: &[u8]) -> Result<()> {
    let full = work.join(path);
    if let Some(dir) = full.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(full, content)?;
    Ok(())
}

fn commit_all(work: &Path, time: i64, msg: &str) -> Result<()> {
    git_at(work, time, &["add", "-A"])?;
    git_at(work, time, &["commit", "-q", "-m", msg])
}

const LIB_RS: &str = "pub fn f() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        \
                      assert_eq!(super::f(), 1);\n    }\n}\n";

/// `demo.git` whose `main` holds a small mixed repo, with history spread over 26 days.
fn fixture(tag: &str) -> Result<(PathBuf, PathBuf)> {
    let base = temp_base(tag);
    let (forge, work) = (base.join("forge"), base.join("work"));
    std::fs::create_dir_all(&forge)?;
    std::fs::create_dir_all(&work)?;
    git_at(&forge, T0, &["init", "-q", "--bare", "-b", "main", "demo.git"])?;
    git_at(&work, T0, &["init", "-q", "-b", "main"])?;
    git_at(&work, T0, &["config", "user.name", "t"])?;
    git_at(&work, T0, &["config", "user.email", "t@local"])?;
    for (path, content) in [
        ("src/lib.rs", LIB_RS),
        ("tests/it.rs", "#[test]\nfn it() {}\n"),
        ("web/app.test.ts", "test('x', () => {});\n"),
        ("web/app.ts", "export const a = 1;\n\nexport const b = 2;\n"),
        ("README.md", "# demo\n\ntext\n"),
        ("Cargo.toml", "[package]\nname = \"demo\"\n"),
        ("Cargo.lock", "# lock\nversion = 4\n"),
        ("target/gen.rs", "fn generated() {}\n"),
        ("web/node_modules/x/index.js", "module.exports = 1;\n"),
        ("run", "#!/bin/sh\necho hi\n"),
        ("LICENSE", "MIT\n"),
        ("ci/ratchet/duplication.d/2026-01-01-0.toml", "ceiling = 0\n"),
        (
            "ci/ratchet/duplication.d/2026-02-01-3.toml",
            "ceiling = 3 # bumped\nnote = \"x\"\n",
        ),
        ("ci/tests/ratio.d/2026-01-01-100.toml", "ceiling = 1.00\n"),
        (
            ".gatekeeper/baseline/rust-complexity.txt",
            "src/a.rs: fn a: over 60 lines\n\nsrc/b.rs: fn b: x\n",
        ),
    ] {
        write(&work, path, content.as_bytes())?;
    }
    write(&work, "src/blob.rs", b"fn a() {}\0\n")?;
    commit_all(&work, T0, "init")?;
    for i in 0..=MAX_HOTSPOT_COMMIT_FILES {
        write(&work, &format!("gen/f{i}.rs"), b"fn g() {}\n")?;
    }
    commit_all(&work, T0 + 20 * DAY, "sweep")?;
    write(&work, "src/lib.rs", format!("{LIB_RS}pub fn g() {{}}\n").as_bytes())?;
    commit_all(&work, T0 + 25 * DAY, "lib")?;
    write(
        &work,
        "src/lib.rs",
        format!("{LIB_RS}pub fn g() {{}}\npub fn h() {{}}\n").as_bytes(),
    )?;
    write(&work, "run", b"#!/bin/sh\necho hi\necho bye\n")?;
    commit_all(&work, T0 + 26 * DAY, "lib and run")?;
    let remote = forge.join("demo.git");
    git_at(&work, T0, &["push", "-q", &remote.to_string_lossy(), "main"])?;
    Ok((base, forge))
}

fn lang<'a>(s: &'a RepoStats, name: &str) -> Option<&'a LanguageStat> {
    s.languages.iter().find(|l| l.language == name)
}

#[test]
fn computes_loc_languages_and_largest_files() -> Result<()> {
    let (base, forge) = fixture("loc")?;
    let (git_ref, commit) = resolve(&forge, "demo", None)?;
    assert_eq!(git_ref, "main");
    let s = compute(&forge, "demo", &commit)?;
    assert_eq!(s.commit, commit);
    assert_eq!(s.commit_time, T0 + 26 * DAY);
    // lib.rs: 3 prod lines + 2 added fns (its 7 #[cfg(test)] lines are test); 41 gen/*.rs; web/app.ts 2; run 3.
    assert_eq!(s.loc.prod_loc, 5 + 41 + 2 + 3);
    // lib.rs tests 7, tests/it.rs 2, web/app.test.ts 1.
    assert_eq!(s.loc.test_loc, 10);
    assert_eq!(s.loc.docs_loc, 2);
    // Cargo.toml + the three ratchet files; Cargo.lock is excluded.
    assert_eq!(s.loc.config_loc, 2 + 1 + 2 + 1);
    assert_eq!(s.loc.total_loc, 51 + 10 + 2 + 6);
    assert!((s.loc.test_pct - 16.4).abs() < f64::EPSILON, "{}", s.loc.test_pct);
    assert_eq!(s.skipped_files, 1, "src/blob.rs has a NUL byte");
    let rust = lang(&s, "Rust").ok_or_else(|| anyhow::anyhow!("no Rust"))?;
    assert_eq!((rust.files, rust.loc), (43, 12 + 2 + 41));
    assert_eq!(s.languages.first().map(|l| l.language.as_str()), Some("Rust"));
    assert_eq!(lang(&s, "Shell").map(|l| l.loc), Some(3));
    assert!(lang(&s, "JavaScript").is_none(), "node_modules is excluded");
    let pct_sum: f64 = s.languages.iter().map(|l| l.loc_pct).sum();
    assert!((pct_sum - 100.0).abs() < 0.5, "{pct_sum}");
    assert_eq!(s.largest_files.len(), TOP_N);
    let top = s.largest_files.first().ok_or_else(|| anyhow::anyhow!("no files"))?;
    assert_eq!((top.path.as_str(), top.prod_loc, top.test_loc), ("src/lib.rs", 5, 7));
    assert!(s
        .largest_files
        .iter()
        .all(|f| f.language != "Markdown" && f.language != "TOML"));
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn hotspots_use_the_commit_window_and_skip_sweeps() -> Result<()> {
    let (base, forge) = fixture("hot")?;
    let (_, commit) = resolve(&forge, "demo", Some("main"))?;
    let s = compute(&forge, "demo", &commit)?;
    let got: Vec<(&str, u64)> = s.hotspots_14d.iter().map(|h| (h.path.as_str(), h.commits)).collect();
    assert_eq!(got, vec![("src/lib.rs", 2), ("run", 1)]);
    assert_eq!(s.hotspots_14d.first().map(|h| h.last_commit_time), Some(T0 + 26 * DAY));
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn parses_gatekeeper_ratchets_and_baselines() -> Result<()> {
    let (base, forge) = fixture("gk")?;
    let (_, commit) = resolve(&forge, "demo", None)?;
    let gk = compute(&forge, "demo", &commit)?.gatekeeper;
    let ratchets: Vec<(&str, &str, Option<f64>)> = gk
        .ratchets
        .iter()
        .map(|r| (r.name.as_str(), r.path.as_str(), r.ceiling))
        .collect();
    assert_eq!(
        ratchets,
        vec![
            ("duplication", "ci/ratchet/duplication.d/2026-02-01-3.toml", Some(3.0)),
            ("ratio", "ci/tests/ratio.d/2026-01-01-100.toml", Some(1.0)),
        ]
    );
    let dup = gk.ratchets.first().ok_or_else(|| anyhow::anyhow!("no ratchet"))?;
    assert_eq!(dup.values.get("note"), Some(&Value::from("x")));
    let b = gk.baselines.first().ok_or_else(|| anyhow::anyhow!("no baseline"))?;
    assert_eq!((b.name.as_str(), b.count), ("rust-complexity", 2));
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn resolve_rejects_bad_and_unknown_refs() -> Result<()> {
    let (base, forge) = fixture("ref")?;
    assert!(matches!(
        resolve(&forge, "demo", Some("nope")),
        Err(BrowseError::NotFound(_))
    ));
    assert!(matches!(
        resolve(&forge, "demo", Some("-x")),
        Err(BrowseError::Invalid(_))
    ));
    assert!(matches!(
        resolve(&forge, "missing", None),
        Err(BrowseError::NotFound(_))
    ));
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn pct_rounds_to_one_decimal() {
    assert!((pct(1, 3) - 33.3).abs() < f64::EPSILON);
    assert!((pct(2, 3) - 66.7).abs() < f64::EPSILON);
    assert!((pct(0, 0)).abs() < f64::EPSILON);
    assert!((pct(5, 5) - 100.0).abs() < f64::EPSILON);
}

#[test]
fn service_caches_per_commit_and_reads_checks_live() -> Result<()> {
    let (base, forge) = fixture("cache")?;
    let svc = crate::AnvilService::open_memory(forge)?;
    let first = svc.repo_stats("demo", None)?;
    assert!(!first.cached);
    assert_eq!(first.git_ref, "main");
    assert_eq!(first.checks.state, "none");
    let commit = first.stats.commit.clone();
    svc.set_check("demo", &commit, "gatekeeper", "pass", "ok", "test")?;
    svc.set_check("demo", &commit, "lint", "running", "", "test")?;
    let second = svc.repo_stats("demo", Some(&commit))?;
    assert!(second.cached, "same commit by sha is a cache hit");
    assert_eq!(second.stats, first.stats);
    assert_eq!(second.computed_at, first.computed_at);
    assert_eq!(
        (
            second.checks.state.as_str(),
            second.checks.passed,
            second.checks.pending
        ),
        ("pending", 1, 1)
    );
    svc.set_check("demo", &commit, "lint", "fail", "", "test")?;
    assert_eq!(svc.repo_stats("demo", Some("main"))?.checks.state, "fail");
    drop(std::fs::remove_dir_all(&base));
    Ok(())
}

#[test]
fn newest_ratchet_compares_date_then_numeric_suffix() {
    let newest = |files: &[&'static str]| files.iter().copied().max_by_key(|p| ratchet_key(p));
    let d = "ci/ratchet/duplication.d/";
    // Unequal digit counts: 10 > 9 numerically, though "9" > "10" as text.
    assert_eq!(
        newest(&["ci/r.d/2026-02-01-9.toml", "ci/r.d/2026-02-01-10.toml"]),
        Some("ci/r.d/2026-02-01-10.toml")
    );
    // The date wins over a larger suffix on an older date.
    assert_eq!(
        newest(&["ci/r.d/2026-03-01-2.toml", "ci/r.d/2026-02-01-100.toml"]),
        Some("ci/r.d/2026-03-01-2.toml")
    );
    assert!(ratchet_key(&format!("{d}2026-02-01-99.toml")) < ratchet_key(&format!("{d}2026-02-01-100.toml")));
}

#[test]
fn ratchet_names_stay_unique_when_dirs_share_a_name() {
    let dirs = ["ci/a/ratio.d", "ci/b/ratio.d", "ci/ratchet/duplication.D"];
    assert_eq!(
        ratchet_names(dirs.iter().copied()),
        vec!["a/ratio", "b/ratio", "duplication"]
    );
    assert_eq!(ratchet_names(["ci/tests/ratio.d"].iter().copied()), vec!["ratio"]);
}

fn run(state: &str) -> CheckRun {
    CheckRun {
        repo: "demo".into(),
        sha: "0".repeat(40),
        name: state.into(),
        state: state.into(),
        summary: String::new(),
        updated_at: 0,
    }
}

#[test]
fn checks_summary_counts_skipped_and_canceled_runs() {
    let s = ChecksSummary::from_runs(vec![run("pass"), run("skipped"), run("neutral")]);
    assert_eq!((s.state.as_str(), s.passed, s.skipped, s.pending), ("pass", 1, 2, 0));
    let s = ChecksSummary::from_runs(vec![run("pass"), run("canceled")]);
    assert_eq!((s.state.as_str(), s.failed), ("fail", 1));
    let s = ChecksSummary::from_runs(vec![run("cancelled"), run("running")]);
    assert_eq!((s.state.as_str(), s.failed, s.pending), ("fail", 1, 1));
    let s = ChecksSummary::from_runs(vec![run("skipped"), run("queued")]);
    assert_eq!((s.state.as_str(), s.skipped, s.pending), ("pending", 1, 1));
}
