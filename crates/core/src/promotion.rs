use crate::git::run_git;
use crate::model::PullRequest;
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    repo: String,
    head: String,
    base: String,
    policy: serde_json::Value,
    validated_at: u64,
    runs: std::collections::BTreeMap<String, u64>,
}

pub(crate) fn authorize(dir: &Path, pr: &PullRequest, approval: Option<(&str, &str)>) -> Result<()> {
    let path = dir.join("promotion.json");
    let guarded = crate::protect::is_production_branch(&pr.base_branch) && (path.try_exists()? || path.is_symlink());
    if !guarded {
        ensure!(approval.is_none(), "snapshot approval requires a guarded target");
        return Ok(());
    }
    ensure!(
        pr.base_branch == "main",
        "guarded `{}` accepts no merges: snapshots can only be promoted to `main`",
        pr.base_branch
    );
    let Some((head, base)) = approval else {
        bail!(
            "guarded target requires local snapshot approval: `main` only accepts a tested staging commit approved on \
             the forge host. Run `drover promote {repo} --prepare HEAD_SHA`, open a PR from `promotion/HEAD_SHA` into \
             `main`, then run `anvil pr merge {repo} NUMBER --allow-main --approve-head HEAD_SHA --approve-base \
             MAIN_SHA`",
            repo = pr.repo
        );
    };
    ensure!(
        pr.head_sha == head && pr.head_branch == format!("promotion/{head}"),
        "approval does not match this snapshot PR: approved {head}, but the PR is `{}` at {}",
        pr.head_branch,
        pr.head_sha
    );
    let policy: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let record: Receipt = serde_json::from_slice(
        &std::fs::read(dir.join("promotion-ready.json")).context("prepare this snapshot with drover promote first")?,
    )?;
    ensure!(
        record.repo == pr.repo && record.head == head && record.base == base && record.policy == policy,
        "candidate, base or promotion policy changed: prepare this snapshot again with drover promote"
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    ensure!(
        now.checked_sub(record.validated_at).is_some_and(|age| age < 600),
        "refresh snapshot verification: the receipt is older than ten minutes, prepare it again with drover promote"
    );
    for key in ["ci", "nightly"] {
        let workflows = policy
            .get(key)
            .and_then(serde_json::Value::as_array)
            .context("missing workflow policy")?;
        ensure!(key != "ci" || !workflows.is_empty(), "promotion needs CI");
        for workflow in workflows {
            let name = workflow.as_str().context("invalid workflow")?;
            ensure!(
                record.runs.get(name).is_some_and(|id| *id > 0),
                "missing evidence for {name}"
            );
        }
    }
    Ok(())
}

struct Landed<'a> {
    label: &'a str,
    tree: &'a str,
    parent: Option<&'a str>,
    is_snapshot: bool,
    is_foreign: bool,
    changes: Vec<Change<'a>>,
}

struct Change<'a> {
    path: &'a str,
    before: (&'a str, &'a str),
    after: (&'a str, &'a str),
}

pub(crate) fn ensure_base_contained(dir: &Path, base: &str, head: &str) -> Result<()> {
    let staging = run_git(&["log", "--first-parent", "--format=%H %T", head], Some(dir))?;
    let staging: Vec<(&str, &str)> = staging.lines().filter_map(|line| line.split_once(' ')).collect();
    let log = run_git(
        &[
            "log",
            "--first-parent",
            "-m",
            "--raw",
            "--no-renames",
            "--format=%T %P%x09%h %s",
            base,
            "--not",
            head,
        ],
        Some(dir),
    )?;
    let landed = parse_landed(&log, &staging);
    let fork = landed.first().and_then(|commit| commit.parent);
    let staged = staged_since_shared(dir, base, head, &staging, fork)?;
    let pending = run_git(&["diff", "--name-only", "--no-renames", base, head], Some(dir))?;
    let undone = undone_commits(&landed, &pending.lines().collect());
    let matched = matched_commits(&landed, staged.iter().rev().copied());
    let joined = landed
        .iter()
        .rposition(|commit| commit.is_snapshot)
        .map_or(0, |newest| newest.saturating_add(1));
    let unmatched_from = if joined < landed.len() {
        matched.max(joined)
    } else {
        matched
    };
    let only_on_base: Vec<&str> = landed
        .iter()
        .enumerate()
        .filter(|(index, _)| *index >= unmatched_from || undone.contains(index))
        .map(|(_, commit)| commit.label)
        .collect();
    ensure!(
        only_on_base.is_empty(),
        "refusing to promote {head}: a normal merge does not give the tested tree, and `main` has work this snapshot \
         is not known to include:\n  {}\nMerge `main` into `staging` with a merge commit (a PR from `main` to \
         `staging`; if it conflicts, resolve it locally and push the merge with the owner token), let its checks \
         pass, then prepare and approve the new staging commit. If a commit above undoes staging work that must stay \
         out, revert that work on `staging` too: the merge may not remove it",
        only_on_base.join("\n  ")
    );
    Ok(())
}

fn parse_landed<'a>(log: &'a str, staging: &[(&str, &str)]) -> Vec<Landed<'a>> {
    let mut landed: Vec<Landed<'a>> = Vec::new();
    for line in log.lines() {
        if let Some(raw) = line.strip_prefix(':') {
            if let (Some(commit), Some(change)) = (landed.last_mut(), parse_change(raw)) {
                commit.changes.push(change);
            }
        } else if let Some((ids, label)) = line.split_once('\t') {
            let mut ids = ids.split_whitespace();
            let tree = ids.next().unwrap_or_default();
            let parent = ids.next();
            let merged = ids.next();
            landed.push(Landed {
                label,
                tree,
                parent,
                is_snapshot: merged.is_some_and(|merged| staging.contains(&(merged, tree))),
                is_foreign: !staging
                    .iter()
                    .any(|(staged, staged_tree)| *staged_tree == tree || merged == Some(*staged)),
                changes: Vec::new(),
            });
        }
    }
    landed.reverse();
    landed
}

fn parse_change(raw: &str) -> Option<Change<'_>> {
    let (meta, path) = raw.split_once('\t')?;
    let mut meta = meta.split(' ');
    let (old_mode, new_mode, old_blob, new_blob) = (meta.next()?, meta.next()?, meta.next()?, meta.next()?);
    Some(Change {
        path,
        before: (old_mode, old_blob),
        after: (new_mode, new_blob),
    })
}

fn undone_commits(landed: &[Landed<'_>], pending: &HashSet<&str>) -> HashSet<usize> {
    let mut newest = HashMap::new();
    let mut undone = HashSet::new();
    for (index, commit) in landed.iter().enumerate().rev() {
        for change in commit.changes.iter().filter(|change| pending.contains(change.path)) {
            let (undone_by, by_snapshot, current) =
                *newest
                    .entry(change.path)
                    .or_insert((index, commit.is_snapshot, change.after));
            let is_lost = commit.is_foreign && change.after != current;
            if by_snapshot || !(is_lost || change.before == current) {
                continue;
            }
            undone.insert(undone_by);
            if is_lost {
                undone.insert(index);
            }
        }
    }
    undone
}

fn staged_since_shared<'a>(
    dir: &Path,
    base: &str,
    head: &str,
    staging: &[(&str, &'a str)],
    fork: Option<&str>,
) -> Result<Vec<&'a str>> {
    let pending = run_git(
        &["rev-list", "--count", "--first-parent", head, "--not", base],
        Some(dir),
    )?;
    let since_shared = pending.trim().parse::<usize>()?.saturating_add(1);
    let after_fork = match fork {
        Some(fork) => run_git(&["rev-list", "--ancestry-path", head, "--not", fork], Some(dir))?,
        None => String::new(),
    };
    let after_fork: HashSet<&str> = after_fork.lines().collect();
    Ok(staging
        .iter()
        .take(since_shared)
        .filter(|(commit, _)| fork.is_none_or(|fork| fork == *commit) || after_fork.contains(commit))
        .map(|(_, tree)| *tree)
        .collect())
}

fn matched_commits<'a>(landed: &[Landed<'_>], mut staged: impl Iterator<Item = &'a str> + Clone) -> usize {
    let mut current = staged.next();
    let mut matched = 0;
    for (index, commit) in landed.iter().enumerate() {
        if current != Some(commit.tree) || matched != index {
            let mut later = staged.clone();
            if !later.any(|tree| tree == commit.tree) {
                continue;
            }
            current = Some(commit.tree);
            staged = later;
        }
        matched = index.saturating_add(1);
    }
    matched
}
