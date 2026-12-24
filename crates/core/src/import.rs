use crate::git::validate_branch_name;
use crate::model::{ImportIssue, ImportPr, ImportRequest};
use crate::service::{ensure_issue_title, parse_issue_state};
use anyhow::{anyhow, ensure, Context, Result};
use std::collections::{BTreeMap, HashSet};

const MAX_IMPORT_NUMBER: u64 = 2_147_483_647;

const PR_STATES: [&str; 3] = ["open", "closed", "merged"];

pub(crate) fn parse_pr_state(state: &str) -> Result<&'static str> {
    PR_STATES
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(state))
        .ok_or_else(|| anyhow!("PR `state` must be `open`, `closed` or `merged`, not `{state}`"))
}

pub(crate) fn validate(req: &ImportRequest) -> Result<()> {
    for item in &req.issues {
        validate_issue(item).with_context(|| format!("cannot import issue #{}", item.number))?;
    }
    for item in &req.prs {
        validate_pr(item).with_context(|| format!("cannot import PR #{}", item.number))?;
    }
    let mut seen = HashSet::new();
    let issues = req.issues.iter().map(|item| item.number);
    for number in issues.chain(req.prs.iter().map(|item| item.number)) {
        ensure!(seen.insert(number), "#{number} is used twice in the import");
    }
    Ok(())
}

pub(crate) fn open_head_branches(req: &ImportRequest) -> impl Iterator<Item = &str> {
    req.prs
        .iter()
        .filter(|pr| is_open(pr))
        .map(|pr| pr.head_branch.as_str())
}

pub(crate) fn settle_head_shas(req: &mut ImportRequest, live_heads: &BTreeMap<String, String>) {
    for pr in &mut req.prs {
        match live_heads.get(&pr.head_branch).filter(|_| is_open(pr)) {
            Some(live) => pr.head_sha.clone_from(live),
            None => pr.head_sha.make_ascii_lowercase(),
        }
    }
}

fn is_open(pr: &ImportPr) -> bool {
    pr.state.eq_ignore_ascii_case("open")
}

fn validate_number(number: u64) -> Result<()> {
    ensure!(
        (1..=MAX_IMPORT_NUMBER).contains(&number),
        "an imported number must be from 1 to {MAX_IMPORT_NUMBER}, not {number}"
    );
    Ok(())
}

fn validate_issue(item: &ImportIssue) -> Result<()> {
    validate_number(item.number)?;
    ensure_issue_title(&item.title)?;
    let state = parse_issue_state(&item.state)?;
    ensure!(
        state == "closed" || item.closed_at.is_none(),
        "`closed_at` is only for a closed issue"
    );
    Ok(())
}

fn validate_pr(item: &ImportPr) -> Result<()> {
    validate_number(item.number)?;
    item.issue.map(validate_number).transpose()?;
    validate_branch_name(&item.head_branch)?;
    validate_branch_name(&item.base_branch)?;
    let merged = parse_pr_state(&item.state)? == "merged";
    ensure!(
        merged || item.merged_at.is_none(),
        "`merged_at` is only for a merged PR"
    );
    ensure!(
        merged || item.merge_sha.is_none(),
        "`merge_sha` is only for a merged PR"
    );
    Ok(())
}
