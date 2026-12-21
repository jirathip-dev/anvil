//! Only the forge host writes these files. Neither PR content nor a check API call grants approval.
use crate::model::PullRequest;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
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
    let guarded = matches!(pr.base_branch.as_str(), "main" | "master") && (path.try_exists()? || path.is_symlink());
    if !guarded {
        ensure!(approval.is_none(), "snapshot approval requires a guarded target");
        return Ok(());
    }
    let (head, base) = approval.context("guarded target requires local snapshot approval")?;
    ensure!(
        pr.base_branch == "main" && pr.head_sha == head && pr.head_branch == format!("promotion/{head}"),
        "approval does not match this snapshot PR"
    );
    let policy: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let record: Receipt = serde_json::from_slice(
        &std::fs::read(dir.join("promotion-ready.json")).context("prepare this snapshot with drover promote first")?,
    )?;
    ensure!(
        record.repo == pr.repo && record.head == head && record.base == base && record.policy == policy,
        "candidate, base or promotion policy changed"
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    ensure!(
        now.checked_sub(record.validated_at).is_some_and(|age| age < 600),
        "refresh snapshot verification"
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
