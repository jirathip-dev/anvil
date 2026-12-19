//! `anvil self-update`: install the newest GitHub Release build of `anvil`, and optionally of `anvil-ui`'s dist.
//!
//! The release workflow publishes `build-<sha7>` for `main` and the prerelease `build-staging-<sha7>` for `staging`,
//! each with one `anvil-<target>` binary per platform and a `SHA256SUMS`. An update downloads the asset beside the
//! live binary as `anvil.new`, checks it against `SHA256SUMS`, checks that `anvil.new --version` names the tag's
//! sha, then renames it over the live binary (one atomic rename; the previous binary stays as `anvil.old`) and
//! restarts `dev.anvil.serve`. Any failure removes `anvil.new` and keeps the live binary. A swap leaves
//! `anvil.restart-pending` until the restart succeeds, so a failed or skipped restart is retried on the next pass.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

pub(crate) const SUMS: &str = "SHA256SUMS";
pub(crate) const UI_ASSET: &str = "anvil-ui-dist.tar.gz";
/// Marks the release an `--ui-dir` holds, so an unchanged UI is not fetched again.
pub(crate) const UI_MARKER: &str = ".anvil-ui-release";
/// Beside the binary while a swapped-in build still waits for its `dev.anvil.serve` restart.
pub(crate) const RESTART_PENDING: &str = ".restart-pending";
/// How often a just-written executable that is still busy (`ETXTBSY`) is retried.
const BUSY_RETRIES: u32 = 6;
/// Releases per page of the tag listing; `latest` reads pages until one holds a build of its channel.
pub(crate) const TAGS_PAGE: usize = 100;

/// Which branch's builds to follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Channel {
    /// `build-<sha7>` releases of `main`
    Main,
    /// `build-staging-<sha7>` prereleases of `staging`
    Staging,
}

impl Channel {
    /// Whether `tag` is a build of this channel.
    pub fn matches(self, tag: &str) -> bool {
        match self {
            Self::Main => tag.strip_prefix("build-").is_some_and(is_sha7),
            Self::Staging => tag.strip_prefix("build-staging-").is_some_and(is_sha7),
        }
    }
}

fn is_sha7(s: &str) -> bool {
    s.len() == 7 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// The sha7 in an `anvil --version` line (`anvil 0.1.0 (abc1234)`); `None` for a dev build.
pub(crate) fn version_sha(text: &str) -> Option<String> {
    let (_, rest) = text.trim().rsplit_once('(')?;
    let sha = rest.strip_suffix(')')?;
    is_sha7(sha).then(|| sha.to_owned())
}

/// The build sha `exe --version` names, when it runs and is a release build.
pub(crate) fn build_sha_of(exe: &Path) -> Option<String> {
    run(Command::new(exe).arg("--version"))
        .ok()
        .as_deref()
        .and_then(version_sha)
}

/// The commit a `build-…-<sha7>` tag was built from.
pub(crate) fn tag_sha(tag: &str) -> Option<&str> {
    tag.rsplit('-').next().filter(|s| is_sha7(s))
}

/// Where releases come from; `Gh` in production, a fake in tests.
pub(crate) trait Releases {
    /// Page `page` (from 1) of `repo`'s release tags, newest first, at most `TAGS_PAGE` long; empty past the end.
    fn tags(&self, repo: &str, page: usize) -> Result<Vec<String>>;
    /// Downloads `assets` of release `tag` of `repo` into `dir`.
    fn download(&self, repo: &str, tag: &str, assets: &[&str], dir: &Path) -> Result<()>;
}

/// The `gh` CLI, which also reaches private repositories with the host's login.
pub(crate) struct Gh;

/// `cmd.output()`, retried while the executable is busy: a file just written can stay open for writing in a child
/// that another thread forked before it was closed, and `exec` fails with `ETXTBSY` until that child execs.
fn output(cmd: &mut Command) -> io::Result<Output> {
    let mut wait = Duration::from_millis(20);
    for _ in 0..BUSY_RETRIES {
        match cmd.output() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(wait);
                wait = wait.saturating_mul(2);
            }
            done => return done,
        }
    }
    cmd.output()
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = output(cmd).with_context(|| format!("running {cmd:?}"))?;
    if !out.status.success() {
        bail!("{cmd:?} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

impl Releases for Gh {
    fn tags(&self, repo: &str, page: usize) -> Result<Vec<String>> {
        let url = format!("repos/{repo}/releases?per_page={TAGS_PAGE}&page={page}");
        // A draft (visible to accounts that can push) may still be uploading its assets. It stays in the page, so
        // the page still counts as full, but under a name no channel matches.
        let jq = r#".[] | if .draft then "draft:" + .tag_name else .tag_name end"#;
        let out = run(Command::new("gh").args(["api", &url, "--jq", jq]))?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn download(&self, repo: &str, tag: &str, assets: &[&str], dir: &Path) -> Result<()> {
        let mut cmd = Command::new("gh");
        cmd.args(["release", "download", tag, "-R", repo, "--clobber", "-D"])
            .arg(dir);
        for a in assets {
            cmd.args(["-p", a]);
        }
        run(&mut cmd).map(drop)
    }
}

/// The newest release of `channel` on `repo`, paging past any number of the other channel's releases.
pub(crate) fn latest(releases: &dyn Releases, repo: &str, channel: Channel) -> Result<String> {
    for page in 1.. {
        let tags = releases.tags(repo, page)?;
        let full = tags.len() >= TAGS_PAGE;
        if let Some(tag) = tags.into_iter().find(|t| channel.matches(t)) {
            return Ok(tag);
        }
        if !full {
            break;
        }
    }
    bail!("no {channel:?} build release on {repo} yet")
}

/// `SHA256SUMS` lines (`<hex>  <name>` or `<hex> *<name>`) as `(hex, name)`.
pub(crate) fn parse_sums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let (hex, name) = l.trim().split_once(char::is_whitespace)?;
            let name = name.trim_start().trim_start_matches('*');
            let ok = hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) && !name.is_empty();
            ok.then(|| (hex.to_ascii_lowercase(), name.to_owned()))
        })
        .collect()
}

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// Checks `dir/name` against the entry for `name` in `dir/SHA256SUMS`.
pub(crate) fn verify(dir: &Path, name: &str) -> Result<PathBuf> {
    let sums = fs::read_to_string(dir.join(SUMS)).with_context(|| format!("reading {SUMS}"))?;
    let want = parse_sums(&sums)
        .into_iter()
        .find_map(|(hex, n)| (n == name).then_some(hex))
        .with_context(|| format!("{SUMS} has no entry for {name}"))?;
    let path = dir.join(name);
    let got = sha256_file(&path)?;
    if got != want {
        bail!("{name}: sha256 {got} differs from {SUMS} ({want}): refused");
    }
    Ok(path)
}

/// `path` with `suffix` appended to its last component (`dist` + `.new` → `dist.new`).
pub(crate) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.components().collect::<PathBuf>().into_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn remove(path: &Path) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
    } else if path.exists() {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

fn fresh_dir(path: &Path) -> Result<()> {
    remove(path)?;
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).with_context(|| format!("chmod {}", path.display()))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// What one `self-update` pass is asked to do.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    pub repo: String,
    pub channel: Channel,
    /// A fixed tag instead of the channel's newest.
    pub tag: Option<String>,
    /// The live binary to replace.
    pub exe: PathBuf,
    /// `anvil-<target>`.
    pub asset: String,
    /// The sha7 of the running build, when it is a release build.
    pub current: Option<String>,
    pub force: bool,
    pub dry_run: bool,
    /// Leave `dev.anvil.serve` alone; the restart stays pending for the next pass.
    pub no_restart: bool,
    /// Also sync `anvil-ui`'s dist into this directory.
    pub ui_dir: Option<PathBuf>,
    pub ui_repo: String,
}

/// What a pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub lines: Vec<String>,
    /// The binary was swapped, so the serve job needs a restart.
    pub swapped: bool,
}

/// Runs one pass into `out`: swaps the binary, then calls `restart` (for `dev.anvil.serve`) while a swap waits for
/// one, then syncs the UI. The restart comes before the UI so a failed UI sync never leaves the old serve running, and
/// a failed restart still lets the UI sync run.
pub(crate) fn run_pass(
    releases: &dyn Releases,
    plan: &Plan,
    restart: &mut dyn FnMut() -> Result<String>,
    out: &mut Outcome,
) -> Result<()> {
    // Each step runs even when an earlier one fails: a failed download must not strand a restart left pending by an
    // earlier pass, and neither may stop the UI sync. A marker this pass wrote for a swap that then failed is left for
    // the next pass, so a swap that keeps failing does not bounce the serve job on every run.
    let pending_before = sibling(&plan.exe, RESTART_PENDING).exists();
    let binary = update_binary(releases, plan, out);
    let restarted = if binary.is_ok() || out.swapped || pending_before {
        restart_if_pending(plan, restart, out)
    } else {
        Ok(())
    };
    let ui = match &plan.ui_dir {
        Some(dir) => update_ui(releases, plan, dir, out),
        None => Ok(()),
    };
    merge(vec![
        ("anvil update", binary),
        ("serve restart", restarted),
        ("anvil-ui sync", ui),
    ])
}

/// Joins step results: `Ok` when all passed, else the first error with the later ones attached as context.
fn merge(steps: Vec<(&str, Result<()>)>) -> Result<()> {
    let mut first: Option<anyhow::Error> = None;
    let mut also = Vec::new();
    for (what, result) in steps {
        if let Err(e) = result {
            if first.is_none() {
                first = Some(e);
            } else {
                also.push(format!("{what} also failed: {e:#}"));
            }
        }
    }
    match first {
        None => Ok(()),
        Some(e) if also.is_empty() => Err(e),
        Some(e) => Err(e.context(also.join("; "))),
    }
}

fn restart_if_pending(plan: &Plan, restart: &mut dyn FnMut() -> Result<String>, out: &mut Outcome) -> Result<()> {
    let pending = sibling(&plan.exe, RESTART_PENDING);
    if !out.swapped && !pending.exists() {
        return Ok(());
    }
    let serve = crate::timer::SERVE;
    if plan.dry_run {
        out.lines.push(format!("would restart {serve}"));
    } else if plan.no_restart {
        out.lines.push(format!(
            "{serve}: not restarted (--no-restart); the next self-update restarts it"
        ));
    } else {
        out.lines.push(restart()?);
        remove(&pending)?;
    }
    Ok(())
}

fn update_binary(releases: &dyn Releases, plan: &Plan, out: &mut Outcome) -> Result<()> {
    let tag = match &plan.tag {
        Some(t) => t.clone(),
        None => latest(releases, &plan.repo, plan.channel)?,
    };
    let sha = tag_sha(&tag).with_context(|| format!("{tag} is not a build-<sha7> tag"))?;
    if !plan.force && plan.current.as_deref() == Some(sha) {
        out.lines.push(format!("anvil is on {tag}"));
        return Ok(());
    }
    let staged = sibling(&plan.exe, ".new");
    if plan.dry_run {
        let exe = plan.exe.display();
        out.lines
            .push(format!("would install {}@{tag} {} to {exe}", plan.repo, plan.asset));
        return Ok(());
    }
    let dl = sibling(&plan.exe, ".download");
    let staging = stage_binary(releases, plan, &tag, sha, &dl, &staged);
    tidy(&dl, "anvil", out);
    // The pending marker goes down before the swap, so once the new binary is live nothing can fail before the
    // restart it needs is recorded. A marker left by a swap that then fails only costs a restart of the same binary.
    let pending = sibling(&plan.exe, RESTART_PENDING);
    let swap = staging
        .and_then(|()| {
            fs::write(&pending, format!("{tag}\n")).with_context(|| format!("writing {}", pending.display()))
        })
        .and_then(|()| swap_in_binary(&staged, &plan.exe));
    if let Err(e) = swap {
        tidy(&staged, "anvil", out);
        return Err(e);
    }
    out.swapped = true;
    out.lines
        .push(format!("anvil: installed {tag} at {}", plan.exe.display()));
    Ok(())
}

/// Keeps the live binary as `exe.old`, then renames `staged` over `exe`.
fn swap_in_binary(staged: &Path, exe: &Path) -> Result<()> {
    let old = sibling(exe, ".old");
    if exe.exists() {
        fs::copy(exe, &old).with_context(|| format!("keeping {}", old.display()))?;
    }
    fs::rename(staged, exe).with_context(|| format!("swapping in {}", exe.display()))
}

/// Removes the scratch file or directory `path`. A failure is only reported, so it never hides the error or result
/// of the step it cleans up after.
fn tidy(path: &Path, what: &str, out: &mut Outcome) {
    if let Err(e) = remove(path) {
        out.lines
            .push(format!("{what}: could not remove {}: {e:#}", path.display()));
    }
}

fn stage_binary(releases: &dyn Releases, plan: &Plan, tag: &str, sha: &str, dl: &Path, staged: &Path) -> Result<()> {
    fresh_dir(dl)?;
    releases.download(&plan.repo, tag, &[plan.asset.as_str(), SUMS], dl)?;
    let file = verify(dl, &plan.asset)?;
    fs::rename(&file, staged).with_context(|| format!("staging {}", staged.display()))?;
    make_executable(staged)?;
    let said = run(Command::new(staged).arg("--version"))?;
    if !said.contains(sha) {
        bail!(
            "{} --version says {:?}, not {sha}: refused",
            staged.display(),
            said.trim()
        );
    }
    Ok(())
}

fn update_ui(releases: &dyn Releases, plan: &Plan, dir: &Path, out: &mut Outcome) -> Result<()> {
    let tag = latest(releases, &plan.ui_repo, plan.channel)?;
    let on = fs::read_to_string(dir.join(UI_MARKER)).unwrap_or_default();
    if !plan.force && on.trim() == tag {
        out.lines.push(format!("anvil-ui is on {tag}"));
        return Ok(());
    }
    if plan.dry_run {
        out.lines.push(format!(
            "would sync {}@{tag} {UI_ASSET} into {}",
            plan.ui_repo,
            dir.display()
        ));
        return Ok(());
    }
    let (dl, staged, old) = (sibling(dir, ".download"), sibling(dir, ".new"), sibling(dir, ".old"));
    let staging = stage_ui(releases, plan, &tag, &dl, &staged);
    tidy(&dl, "anvil-ui", out);
    if let Err(e) = staging.and_then(|()| swap_dir(&staged, dir, &old, &|from, to| fs::rename(from, to), out)) {
        tidy(&staged, "anvil-ui", out);
        return Err(e);
    }
    out.lines.push(format!("anvil-ui: synced {tag} into {}", dir.display()));
    Ok(())
}

type Rename<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

/// Moves `live` aside to `old` and `staged` into `live`: two renames, so a request between them finds no dist, but
/// never a half-written one. When the second move fails, `old` goes back to `live`, so the
/// previous dist keeps serving; an `old` left by an interrupted swap with no `live` is kept for that rollback.
fn swap_dir(staged: &Path, live: &Path, old: &Path, rename: Rename<'_>, out: &mut Outcome) -> Result<()> {
    if live.exists() {
        remove(old)?;
        rename(live, old).with_context(|| format!("moving aside {}", live.display()))?;
    }
    if let Err(e) = rename(staged, live) {
        let err = anyhow::Error::new(e).context(format!("swapping in {}", live.display()));
        if old.exists() {
            if let Err(back) = rename(old, live) {
                let (live, old) = (live.display(), old.display());
                return Err(err.context(format!(
                    "restoring {live} failed too ({back}); the previous dist is at {old}"
                )));
            }
        }
        return Err(err);
    }
    tidy(old, "anvil-ui", out);
    Ok(())
}

fn stage_ui(releases: &dyn Releases, plan: &Plan, tag: &str, dl: &Path, staged: &Path) -> Result<()> {
    fresh_dir(dl)?;
    releases.download(&plan.ui_repo, tag, &[UI_ASSET, SUMS], dl)?;
    let tarball = verify(dl, UI_ASSET)?;
    remove(staged)?;
    let unpack = sibling(staged, ".unpack");
    let unpacked = unpack_ui(&tarball, tag, &unpack, staged);
    let tidied = remove(&unpack);
    unpacked.and(tidied)?;
    fs::write(staged.join(UI_MARKER), format!("{tag}\n")).context("writing the UI release marker")?;
    Ok(())
}

/// The directory under `unpack` holding the dist: `unpack` itself when `index.html` is at the tarball root, or its
/// single top-level `dist/` when the tarball packs that directory (`dist/index.html`).
fn ui_root(unpack: &Path) -> Result<Option<PathBuf>> {
    if unpack.join("index.html").is_file() {
        return Ok(Some(unpack.to_path_buf()));
    }
    let entries = fs::read_dir(unpack)
        .with_context(|| format!("reading {}", unpack.display()))?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()
        .with_context(|| format!("reading {}", unpack.display()))?;
    let dist = unpack.join("dist");
    let single_dist = matches!(entries.as_slice(), [only] if only == "dist");
    Ok((single_dist && dist.join("index.html").is_file()).then_some(dist))
}

/// Unpacks `tarball` into the scratch dir `unpack` and moves its dist root (see [`ui_root`]) to `staged`.
fn unpack_ui(tarball: &Path, tag: &str, unpack: &Path, staged: &Path) -> Result<()> {
    fresh_dir(unpack)?;
    run(Command::new("tar").arg("-xzf").arg(tarball).arg("-C").arg(unpack))?;
    let Some(root) = ui_root(unpack)? else {
        bail!("{UI_ASSET} of {tag} has no index.html at its root or under a single dist/: refused");
    };
    fs::rename(&root, staged).with_context(|| format!("moving {} to {}", root.display(), staged.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const SHA: &str = "abc1234";
    const TAG: &str = "build-abc1234";
    const ASSET: &str = "anvil-test-target";

    type Assets = Vec<(String, Vec<u8>)>;

    /// Releases served from memory: `files[(repo, tag)]` maps asset names to bytes.
    #[derive(Default)]
    struct Fake {
        tags: HashMap<String, Vec<String>>,
        files: HashMap<(String, String), Assets>,
        downloads: RefCell<Vec<String>>,
    }

    impl Fake {
        fn release(mut self, repo: &str, tag: &str, assets: &[(&str, Vec<u8>)], sums_for: &[&str]) -> Self {
            let mut files: Vec<(String, Vec<u8>)> = assets.iter().map(|(n, b)| ((*n).to_owned(), b.clone())).collect();
            let sums: String = files
                .iter()
                .filter(|(n, _)| sums_for.contains(&n.as_str()))
                .map(|(n, b)| {
                    let hex: String = Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect();
                    format!("{hex}  {n}\n")
                })
                .collect();
            files.push((SUMS.to_owned(), sums.into_bytes()));
            self.tags.entry(repo.to_owned()).or_default().push(tag.to_owned());
            self.files.insert((repo.to_owned(), tag.to_owned()), files);
            self
        }
    }

    impl Releases for Fake {
        fn tags(&self, repo: &str, page: usize) -> Result<Vec<String>> {
            let all = self.tags.get(repo).cloned().unwrap_or_default();
            Ok(all.into_iter().skip((page - 1) * TAGS_PAGE).take(TAGS_PAGE).collect())
        }

        fn download(&self, repo: &str, tag: &str, assets: &[&str], dir: &Path) -> Result<()> {
            self.downloads.borrow_mut().push(format!("{repo}@{tag}"));
            let files = self
                .files
                .get(&(repo.to_owned(), tag.to_owned()))
                .context("no such release")?;
            for want in assets {
                let (_, bytes) = files.iter().find(|(n, _)| n == want).context("no such asset")?;
                fs::write(dir.join(want), bytes)?;
            }
            Ok(())
        }
    }

    const RESTARTED: &str = "dev.anvil.serve: restarted";

    fn pass(releases: &dyn Releases, plan: &Plan) -> Result<Outcome> {
        let mut out = Outcome::default();
        run_pass(releases, plan, &mut || Ok(RESTARTED.to_owned()), &mut out)?;
        Ok(out)
    }

    fn temp(name: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("anvil-update-{name}-{}", std::process::id()));
        remove(&dir)?;
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn script(says: &str) -> Vec<u8> {
        format!("#!/bin/sh\necho 'anvil 0.1.0 ({says})'\n").into_bytes()
    }

    fn plan(dir: &Path) -> Plan {
        Plan {
            repo: "o/anvil".to_owned(),
            channel: Channel::Main,
            tag: None,
            exe: dir.join("anvil"),
            asset: ASSET.to_owned(),
            current: Some("0000000".to_owned()),
            force: false,
            dry_run: false,
            no_restart: false,
            ui_dir: None,
            ui_repo: "o/anvil-ui".to_owned(),
        }
    }

    #[test]
    fn channels_pick_their_own_tags() -> Result<()> {
        assert!(Channel::Main.matches("build-abc1234"));
        assert!(!Channel::Main.matches("build-staging-abc1234"));
        assert!(!Channel::Main.matches("v1.2.3"));
        assert!(Channel::Staging.matches("build-staging-abc1234"));
        assert!(!Channel::Staging.matches("build-abc1234"));
        assert_eq!(tag_sha("build-staging-abc1234"), Some(SHA));
        assert_eq!(tag_sha("v1.2.3"), None);
        let fake = Fake::default()
            .release("r", "build-staging-1111111", &[], &[])
            .release("r", "build-2222222", &[], &[])
            .release("r", "build-3333333", &[], &[]);
        assert_eq!(latest(&fake, "r", Channel::Main)?, "build-2222222");
        assert_eq!(latest(&fake, "r", Channel::Staging)?, "build-staging-1111111");
        assert!(latest(&fake, "none", Channel::Main).is_err());
        Ok(())
    }

    #[test]
    fn a_draft_release_is_never_picked() -> Result<()> {
        assert!(!Channel::Main.matches("draft:build-abc1234"));
        assert!(!Channel::Staging.matches("draft:build-staging-abc1234"));
        let fake = Fake::default()
            .release("r", "draft:build-staging-1111111", &[], &[])
            .release("r", "draft:build-2222222", &[], &[])
            .release("r", "build-3333333", &[], &[]);
        assert_eq!(latest(&fake, "r", Channel::Main)?, "build-3333333");
        assert!(latest(&fake, "r", Channel::Staging).is_err());
        Ok(())
    }

    #[test]
    fn latest_pages_past_a_full_page_of_the_other_channel() -> Result<()> {
        let mut fake = Fake::default();
        for i in 0..(TAGS_PAGE * 2 + 5) {
            fake = fake.release("r", &format!("build-staging-{i:07x}"), &[], &[]);
        }
        fake = fake.release("r", "build-2222222", &[], &[]);
        assert_eq!(latest(&fake, "r", Channel::Main)?, "build-2222222");
        assert_eq!(latest(&fake, "r", Channel::Staging)?, "build-staging-0000000");
        let only_staging = Fake::default().release("s", "build-staging-1111111", &[], &[]);
        assert!(latest(&only_staging, "s", Channel::Main).is_err());
        Ok(())
    }

    #[test]
    fn sums_parse_both_shasum_forms_and_skip_junk() {
        let a = "a".repeat(64);
        let text = format!("{a}  anvil-x\n{}  *anvil-y\nnot a line\nabc  short\n", "B".repeat(64));
        assert_eq!(
            parse_sums(&text),
            vec![(a, "anvil-x".to_owned()), ("b".repeat(64), "anvil-y".to_owned())]
        );
    }

    #[test]
    fn sibling_appends_to_the_last_component() {
        assert_eq!(sibling(Path::new("/a/dist/"), ".new"), PathBuf::from("/a/dist.new"));
        assert_eq!(
            sibling(Path::new("/bin/anvil"), ".old"),
            PathBuf::from("/bin/anvil.old")
        );
    }

    #[test]
    fn update_swaps_a_verified_binary_and_keeps_the_old_one() -> Result<()> {
        let dir = temp("swap")?;
        let p = plan(&dir);
        fs::write(&p.exe, "old")?;
        let fake = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET]);
        let out = pass(&fake, &p)?;
        assert!(out.swapped);
        assert_eq!(out.lines.last().map(String::as_str), Some(RESTARTED));
        assert_eq!(fs::read(&p.exe)?, script(SHA));
        assert_eq!(fs::read_to_string(dir.join("anvil.old"))?, "old");
        assert!(!dir.join("anvil.new").exists() && !dir.join("anvil.download").exists());
        assert_eq!(
            run(Command::new(&p.exe).arg("--version"))?.trim(),
            "anvil 0.1.0 (abc1234)"
        );
        remove(&dir)
    }

    #[test]
    fn an_unwritable_restart_marker_keeps_the_live_binary() -> Result<()> {
        let dir = temp("marker")?;
        let p = plan(&dir);
        fs::write(&p.exe, "old")?;
        fs::create_dir_all(dir.join("anvil.restart-pending").join("blocker"))?;
        let fake = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET]);
        let err = pass(&fake, &p).err().context("refused")?;
        assert!(format!("{err:#}").contains("restart-pending"), "{err:#}");
        assert_eq!(fs::read_to_string(&p.exe)?, "old");
        assert!(!dir.join("anvil.new").exists() && !dir.join("anvil.download").exists());
        remove(&dir)
    }

    #[test]
    fn a_swap_that_fails_records_the_restart_and_removes_the_staged_binary() -> Result<()> {
        let dir = temp("swapfail")?;
        let p = plan(&dir);
        fs::write(&p.exe, "old")?;
        fs::create_dir_all(dir.join("anvil.old").join("blocker"))?;
        let fake = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET]);
        let err = pass(&fake, &p).err().context("refused")?;
        assert!(format!("{err:#}").contains("keeping"), "{err:#}");
        assert_eq!(fs::read_to_string(&p.exe)?, "old");
        assert!(!dir.join("anvil.new").exists());
        assert!(dir.join("anvil.restart-pending").is_file());
        remove(&dir)
    }

    #[test]
    fn a_checksum_mismatch_keeps_the_live_binary() -> Result<()> {
        let dir = temp("badsum")?;
        let p = plan(&dir);
        fs::write(&p.exe, "old")?;
        let mut fake = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET]);
        if let Some(files) = fake.files.get_mut(&("o/anvil".to_owned(), TAG.to_owned())) {
            if let Some((_, bytes)) = files.iter_mut().find(|(n, _)| n == ASSET) {
                bytes.extend_from_slice(b"# tampered\n");
            }
        }
        let err = pass(&fake, &p).err().context("refused")?;
        assert!(err.to_string().contains("differs from SHA256SUMS"), "{err}");
        assert_eq!(fs::read_to_string(&p.exe)?, "old");
        assert!(!dir.join("anvil.new").exists());
        remove(&dir)
    }

    #[test]
    fn a_missing_sum_or_wrong_version_is_refused() -> Result<()> {
        let dir = temp("refuse")?;
        let p = plan(&dir);
        fs::write(&p.exe, "old")?;
        let unsummed = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[]);
        let err = pass(&unsummed, &p).err().context("no sum")?;
        assert!(err.to_string().contains("has no entry"), "{err}");
        let liar = Fake::default().release("o/anvil", TAG, &[(ASSET, script("fffffff"))], &[ASSET]);
        let err = pass(&liar, &p).err().context("wrong version")?;
        assert!(err.to_string().contains("not abc1234"), "{err}");
        assert_eq!(fs::read_to_string(&p.exe)?, "old");
        assert!(!dir.join("anvil.new").exists());
        remove(&dir)
    }

    #[test]
    fn current_build_dry_run_and_force() -> Result<()> {
        let dir = temp("noop")?;
        let mut p = plan(&dir);
        fs::write(&p.exe, "old")?;
        let fake = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET]);
        p.current = Some(SHA.to_owned());
        assert_eq!(pass(&fake, &p)?.lines, vec!["anvil is on build-abc1234".to_owned()]);
        p.current = None;
        p.dry_run = true;
        let out = pass(&fake, &p)?;
        assert!(!out.swapped && out.lines.iter().any(|l| l.starts_with("would install")));
        assert!(fake.downloads.borrow().is_empty());
        p.dry_run = false;
        p.current = Some(SHA.to_owned());
        p.force = true;
        assert!(pass(&fake, &p)?.swapped);
        remove(&dir)
    }

    fn tarball(dir: &Path, files: &[(&str, &str)]) -> Result<Vec<u8>> {
        let src = dir.join("ui-src");
        fresh_dir(&src)?;
        for (n, body) in files {
            let path = src.join(n);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, body)?;
        }
        let out = dir.join("ui.tar.gz");
        run(Command::new("tar").arg("-czf").arg(&out).arg("-C").arg(&src).arg("."))?;
        Ok(fs::read(out)?)
    }

    #[test]
    fn ui_dist_is_swapped_in_whole_and_skipped_when_current() -> Result<()> {
        let dir = temp("ui")?;
        let ui = dir.join("dist");
        fs::create_dir_all(&ui)?;
        fs::write(ui.join("index.html"), "old")?;
        let mut p = plan(&dir);
        p.current = Some(SHA.to_owned());
        p.ui_dir = Some(ui.clone());
        let tgz = tarball(&dir, &[("index.html", "new"), ("app.js", "js")])?;
        let fake = Fake::default()
            .release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET])
            .release("o/anvil-ui", "build-ddddddd", &[(UI_ASSET, tgz)], &[UI_ASSET]);
        let out = pass(&fake, &p)?;
        assert!(!out.swapped);
        assert!(out
            .lines
            .contains(&format!("anvil-ui: synced build-ddddddd into {}", ui.display())));
        assert_eq!(fs::read_to_string(ui.join("index.html"))?, "new");
        assert_eq!(fs::read_to_string(ui.join("app.js"))?, "js");
        assert_eq!(fs::read_to_string(ui.join(UI_MARKER))?.trim(), "build-ddddddd");
        assert!(!dir.join("dist.old").exists() && !dir.join("dist.new").exists());
        let again = pass(&fake, &p)?;
        assert!(again.lines.contains(&"anvil-ui is on build-ddddddd".to_owned()));
        assert_eq!(fake.downloads.borrow().len(), 1);
        remove(&dir)
    }

    #[test]
    fn a_failed_ui_sync_still_restarts_the_swapped_serve() -> Result<()> {
        let dir = temp("uiafter")?;
        let mut p = plan(&dir);
        p.ui_dir = Some(dir.join("dist"));
        let fake = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET]);
        let mut out = Outcome::default();
        let mut restarts = 0;
        let mut restart = || {
            restarts += 1;
            Ok(RESTARTED.to_owned())
        };
        let err = run_pass(&fake, &p, &mut restart, &mut out)
            .err()
            .context("no UI release")?;
        assert!(err.to_string().contains("no Main build release on o/anvil-ui"), "{err}");
        assert_eq!((out.swapped, restarts), (true, 1));
        assert_eq!(fs::read(&p.exe)?, script(SHA));
        remove(&dir)
    }

    #[test]
    fn version_sha_reads_release_builds_only() {
        assert_eq!(version_sha("anvil 0.1.0 (abc1234)\n"), Some(SHA.to_owned()));
        assert_eq!(version_sha("anvil 0.1.0 (dev)"), None);
        assert_eq!(version_sha("anvil 0.1.0"), None);
    }

    #[test]
    fn a_failed_restart_is_retried_on_the_next_pass_and_the_ui_still_syncs() -> Result<()> {
        let dir = temp("restartfail")?;
        let ui = dir.join("dist");
        let mut p = plan(&dir);
        p.ui_dir = Some(ui.clone());
        fs::write(&p.exe, "old")?;
        let tgz = tarball(&dir, &[("index.html", "new")])?;
        let fake = Fake::default()
            .release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET])
            .release("o/anvil-ui", "build-ddddddd", &[(UI_ASSET, tgz)], &[UI_ASSET]);
        let mut out = Outcome::default();
        let err = run_pass(&fake, &p, &mut || anyhow::bail!("launchctl down"), &mut out)
            .err()
            .context("restart failed")?;
        assert!(err.to_string().contains("launchctl down"), "{err}");
        assert_eq!(fs::read_to_string(ui.join("index.html"))?, "new");
        assert!(dir.join("anvil.restart-pending").exists());
        p.current = Some(SHA.to_owned());
        let again = pass(&fake, &p)?;
        assert!(!again.swapped);
        assert!(again.lines.contains(&RESTARTED.to_owned()), "{:?}", again.lines);
        assert!(!dir.join("anvil.restart-pending").exists());
        assert!(!pass(&fake, &p)?.lines.contains(&RESTARTED.to_owned()));
        remove(&dir)
    }

    #[test]
    fn a_failed_binary_update_still_runs_a_pending_restart() -> Result<()> {
        let dir = temp("binaryfail")?;
        let p = plan(&dir);
        fs::write(&p.exe, "live")?;
        fs::write(dir.join("anvil.restart-pending"), "")?;
        let fake = Fake::default();
        let mut out = Outcome::default();
        let mut restarts = 0;
        let mut restart = || {
            restarts += 1;
            Ok(RESTARTED.to_owned())
        };
        let err = run_pass(&fake, &p, &mut restart, &mut out)
            .err()
            .context("no anvil release")?;
        assert!(err.to_string().contains("o/anvil"), "{err}");
        assert_eq!(restarts, 1);
        assert!(out.lines.contains(&RESTARTED.to_owned()), "{:?}", out.lines);
        assert!(!dir.join("anvil.restart-pending").exists());
        assert_eq!(fs::read_to_string(&p.exe)?, "live");
        remove(&dir)
    }

    #[test]
    fn merge_keeps_the_first_error_and_attaches_the_rest() {
        assert!(merge(vec![("a", Ok(())), ("b", Ok(()))]).is_ok());
        let err = merge(vec![
            ("a", Err(anyhow::anyhow!("one"))),
            ("b", Ok(())),
            ("c", Err(anyhow::anyhow!("two"))),
        ])
        .err()
        .map_or_default(|e| format!("{e:#}"));
        assert!(err.contains("one") && err.contains("c also failed: two"), "{err}");
    }

    #[test]
    fn no_restart_leaves_the_restart_pending() -> Result<()> {
        let dir = temp("norestart")?;
        let mut p = plan(&dir);
        p.no_restart = true;
        let fake = Fake::default().release("o/anvil", TAG, &[(ASSET, script(SHA))], &[ASSET]);
        let out = pass(&fake, &p)?;
        assert!(out.swapped && !out.lines.contains(&RESTARTED.to_owned()));
        assert!(dir.join("anvil.restart-pending").exists());
        p.no_restart = false;
        p.current = Some(SHA.to_owned());
        assert!(pass(&fake, &p)?.lines.contains(&RESTARTED.to_owned()));
        remove(&dir)
    }

    fn failing_swap_in(staged: &Path) -> impl Fn(&Path, &Path) -> io::Result<()> + '_ {
        move |from, to| {
            if from == staged {
                return Err(io::Error::other("disk full"));
            }
            fs::rename(from, to)
        }
    }

    #[test]
    fn a_failed_ui_swap_puts_the_live_dist_back() -> Result<()> {
        let dir = temp("uirollback")?;
        let (live, staged, old) = (dir.join("dist"), dir.join("dist.new"), dir.join("dist.old"));
        for (d, body) in [(&live, "old"), (&staged, "new")] {
            fs::create_dir_all(d)?;
            fs::write(d.join("index.html"), body)?;
        }
        let mut out = Outcome::default();
        let err = swap_dir(&staged, &live, &old, &failing_swap_in(&staged), &mut out)
            .err()
            .context("swap failed")?;
        assert!(format!("{err:#}").contains("disk full"), "{err:#}");
        assert_eq!(fs::read_to_string(live.join("index.html"))?, "old");
        assert!(!old.exists());
        fs::remove_dir_all(&live)?;
        fs::create_dir_all(&old)?;
        fs::write(old.join("index.html"), "interrupted")?;
        assert!(swap_dir(&staged, &live, &old, &failing_swap_in(&staged), &mut out).is_err());
        assert_eq!(fs::read_to_string(live.join("index.html"))?, "interrupted");
        remove(&dir)
    }

    #[test]
    fn ui_without_index_html_keeps_the_live_dist() -> Result<()> {
        let dir = temp("uibad")?;
        let ui = dir.join("dist");
        fs::create_dir_all(&ui)?;
        fs::write(ui.join("index.html"), "old")?;
        let mut p = plan(&dir);
        p.current = Some(SHA.to_owned());
        p.ui_dir = Some(ui.clone());
        let tgz = tarball(&dir, &[("other.html", "x")])?;
        let fake = Fake::default().release("o/anvil", TAG, &[], &[]).release(
            "o/anvil-ui",
            "build-ddddddd",
            &[(UI_ASSET, tgz)],
            &[UI_ASSET],
        );
        let err = pass(&fake, &p).err().context("refused")?;
        assert!(err.to_string().contains("no index.html"), "{err}");
        assert_eq!(fs::read_to_string(ui.join("index.html"))?, "old");
        assert!(!dir.join("dist.new").exists() && !dir.join("dist.new.unpack").exists());
        remove(&dir)
    }

    #[test]
    fn ui_root_accepts_index_at_the_root_or_under_a_single_dist() -> Result<()> {
        let dir = temp("uiroot")?;
        let at_root = dir.join("root");
        fs::create_dir_all(at_root.join("dist"))?;
        fs::write(at_root.join("index.html"), "x")?;
        assert_eq!(ui_root(&at_root)?, Some(at_root.clone()));
        let nested = dir.join("nested");
        fs::create_dir_all(nested.join("dist/@"))?;
        fs::write(nested.join("dist/index.html"), "x")?;
        assert_eq!(ui_root(&nested)?, Some(nested.join("dist")));
        fs::write(nested.join("extra.txt"), "x")?;
        assert_eq!(
            ui_root(&nested)?,
            None,
            "dist/ beside other entries is not a single leading dist/"
        );
        let empty_dist = dir.join("emptydist");
        fs::create_dir_all(empty_dist.join("dist"))?;
        assert_eq!(ui_root(&empty_dist)?, None);
        remove(&dir)
    }

    #[test]
    fn a_ui_tarball_with_a_leading_dist_dir_is_unpacked_without_it() -> Result<()> {
        let dir = temp("uidist")?;
        let ui = dir.join("dist");
        fs::create_dir_all(&ui)?;
        fs::write(ui.join("index.html"), "old")?;
        let mut p = plan(&dir);
        p.current = Some(SHA.to_owned());
        p.ui_dir = Some(ui.clone());
        let tgz = tarball(&dir, &[("dist/index.html", "new"), ("dist/@/app.js", "js")])?;
        let fake = Fake::default().release("o/anvil", TAG, &[], &[]).release(
            "o/anvil-ui",
            "build-66a4faf",
            &[(UI_ASSET, tgz)],
            &[UI_ASSET],
        );
        let out = pass(&fake, &p)?;
        assert!(out
            .lines
            .contains(&format!("anvil-ui: synced build-66a4faf into {}", ui.display())));
        assert_eq!(fs::read_to_string(ui.join("index.html"))?, "new");
        assert_eq!(fs::read_to_string(ui.join("@/app.js"))?, "js");
        assert!(!ui.join("dist").exists());
        assert_eq!(fs::read_to_string(ui.join(UI_MARKER))?.trim(), "build-66a4faf");
        assert!(!dir.join("dist.new").exists() && !dir.join("dist.new.unpack").exists());
        remove(&dir)
    }
}
