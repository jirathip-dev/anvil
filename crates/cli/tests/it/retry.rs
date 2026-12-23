use crate::support::{run_script, stdout, write_script, TempDir};
use anyhow::{Context, Result};
use std::fs;

const SCRIPT: &str = include_str!("../../../../scripts/retry-lost-runner.sh");
const WORKFLOW: &str = include_str!("../../../../.github/workflows/retry.yml");

const FAKE_GH: &str = r#"#!/bin/sh
attempt=$(cat attempt)
note() { printf '[{"annotation_level": "notice", "message": "queue"}, {"annotation_level": "failure", "message": "%s"}]' "$1"; }
case "$*" in
  *"--method POST "*)
    echo "$*" >> log
    [ "$(grep -c "$*" log)" -gt "$ERRORS" ] || exit 1
    echo "$((attempt + 1))" > attempt ;;
  */check-runs/1/*) note "The job was not acquired by Runner of type hosted even after multiple attempts" ;;
  */check-runs/2/*) note "Canceling since a higher priority waiting request for ci exists" ;;
  */check-runs/*) echo "[]" ;;
  */jobs*) echo "{\"jobs\": [$JOBS]}" ;;
  */matching-refs/*) printf '[{"ref": "refs/heads/staging-2", "object": {"sha": "other"}},
    {"ref": "refs/heads/staging", "object": {"sha": "%s"}}]' "$HEAD" ;;
  */workflows/*)
    if grep -q "$*" log; then busy=completed; else busy=in_progress; fi
    echo "$*" >> log
    echo "{\"workflow_runs\": [{\"id\": 7, \"status\": \"queued\"}, {\"id\": 8, \"status\": \"$busy\"}]}" ;;
  *)
    if [ "$attempt" -ge "$PASS_AT" ]; then CONCLUSION=success; fi
    printf '{"status": "completed", "conclusion": "%s", "event": "%s", "run_attempt": %s, "head_branch": "staging",
      "head_sha": "abc", "path": ".github/workflows/%s"}' "$CONCLUSION" "$EVENT" "$attempt" "$FILE" ;;
esac
"#;

const FAKE_SLEEP: &str = r#"#!/bin/sh
echo "sleep $1" >> log
if [ "$1" = "$RERUN_DURING" ]; then echo 2 > attempt; fi
[ "$(wc -l < log)" -lt 40 ]
"#;

const LOST: &str = r#"{"id": 1, "name": "mac", "conclusion": "cancelled", "steps": []}"#;
const SUPERSEDED: &str = r#"{"id": 2, "name": "mac", "conclusion": "cancelled", "steps": []}"#;
const UNEXPLAINED: &str = r#"{"id": 3, "name": "mac", "conclusion": "cancelled", "steps": []}"#;
const BROKEN: &str = r#"{"id": 1, "name": "linux", "conclusion": "failure", "steps": [{}, {}]}"#;
const PASSED: &str = r#"{"id": 3, "name": "linux", "conclusion": "success", "steps": [{}]}"#;
const SKIPPED: &str = r#"{"id": 3, "name": "publish", "conclusion": "skipped", "steps": []}"#;

fn retry(command: &str, attempt: u32, env: &[(&str, &str)]) -> Result<(String, String)> {
    let test = std::thread::current().name().unwrap_or("test").replace("::", "-");
    let tmp = TempDir::new(&test)?;
    write_script(&tmp.0.join("gh"), FAKE_GH)?;
    write_script(&tmp.0.join("sleep"), FAKE_SLEEP)?;
    fs::write(tmp.0.join("attempt"), attempt.to_string())?;
    fs::write(tmp.0.join("log"), "")?;
    let run = [
        ("REPO", "o/r"),
        ("RUN_ID", "7"),
        ("WAITS", "15 30 60"),
        ("JOBS", LOST),
        ("HEAD", "abc"),
    ];
    let state = [
        ("FILE", "ci.yml"),
        ("EVENT", "push"),
        ("CONCLUSION", "failure"),
        ("PASS_AT", "99"),
    ];
    let env = [&run[..], &state, &[("RERUN_DURING", ""), ("ERRORS", "0")], env].concat();
    let said = stdout("retry-lost-runner.sh", &run_script(&tmp.0, SCRIPT, &[command], &env)?)?;
    Ok((said, fs::read_to_string(tmp.0.join("log"))?))
}

fn verdict(attempt: u32, env: &[(&str, &str)]) -> Result<String> {
    Ok(retry("decide", attempt, env)?.0.trim().to_owned())
}

#[test]
fn only_a_run_lost_to_capacity_is_retried() -> Result<()> {
    for (jobs, want) in [
        (vec![LOST], "retry"),
        (vec![LOST, PASSED, SKIPPED, LOST], "retry"),
        (vec![LOST, BROKEN], "stop: 'linux' ran and failed"),
        (vec![BROKEN], "stop: 'linux' ran and failed"),
        (vec![LOST, SUPERSEDED], "stop: 'mac' did not fail for want of a runner"),
        (vec![UNEXPLAINED], "stop: 'mac' did not fail for want of a runner"),
        (vec![PASSED], "stop: no failed job"),
    ] {
        assert_eq!(verdict(1, &[("JOBS", &jobs.join(","))])?, want, "{jobs:?}");
    }
    Ok(())
}

#[test]
fn cancelled_and_pull_request_runs_and_old_ci_commits_are_not_retried() -> Result<()> {
    for (env, want) in [
        (
            [("CONCLUSION", "cancelled"), ("FILE", "ci.yml")],
            "stop: the run is completed/cancelled",
        ),
        (
            [("EVENT", "pull_request"), ("FILE", "ci.yml")],
            "stop: a pull_request run is not retried",
        ),
        ([("EVENT", "schedule"), ("FILE", "nightly.yml")], "retry"),
        (
            [("HEAD", "def"), ("FILE", "ci.yml")],
            "stop: abc is no longer the head of staging",
        ),
        ([("HEAD", "def"), ("FILE", "nightly.yml")], "retry"),
        ([("HEAD", "def"), ("FILE", "release.yml")], "retry"),
    ] {
        assert_eq!(verdict(1, &env)?, want, "{env:?}");
    }
    Ok(())
}

#[test]
fn retries_are_spaced_out_and_capped() -> Result<()> {
    let (said, log) = retry("watch", 1, &[])?;
    let waits: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("sleep ")).collect();
    assert_eq!(waits, ["900", "60", "1800", "3600"], "{said}");
    assert_eq!(log.matches("runs/7/rerun-failed-jobs\n").count(), 3, "{said}");
    assert_eq!(verdict(3, &[])?, "retry");
    assert_eq!(verdict(4, &[])?, "stop: attempt 4 was the last of 4");
    assert_eq!(retry("watch", 4, &[])?.1, "");
    Ok(())
}

#[test]
fn it_waits_for_the_branch_and_leaves_a_passed_or_re_run_run_alone() -> Result<()> {
    let (said, log) = retry("watch", 1, &[("PASS_AT", "2"), ("FILE", "release.yml")])?;
    let look = "api --method GET repos/o/r/actions/workflows/release.yml/runs -f branch=staging -f per_page=50";
    let rerun = "api --method POST repos/o/r/actions/runs/7/rerun-failed-jobs";
    assert_eq!(log, format!("sleep 900\n{look}\nsleep 60\n{look}\n{rerun}\n"), "{said}");
    assert!(
        said.ends_with("attempt 2: stop: the run is completed/success\n"),
        "{said}"
    );
    let (said, log) = retry("watch", 1, &[("PASS_AT", "2"), ("RERUN_DURING", "900")])?;
    assert!(
        log == "sleep 900\n" && said.contains("someone else re-ran it\n"),
        "{said}{log}"
    );
    Ok(())
}

#[test]
fn a_failed_re_run_request_is_sent_again_unless_it_was_taken() -> Result<()> {
    for (errors, taken_during, want) in [("2", "", ["900", "10", "30"].as_slice()), ("1", "10", &["900", "10"])] {
        let env = [
            ("PASS_AT", "2"),
            ("FILE", "ci.yml"),
            ("ERRORS", errors),
            ("RERUN_DURING", taken_during),
        ];
        let (said, log) = retry("watch", 1, &env)?;
        let waits: Vec<&str> = log
            .lines()
            .filter_map(|l| l.strip_prefix("sleep "))
            .filter(|w| *w != "60")
            .collect();
        assert_eq!(waits, want, "{said}");
        let requests = log.matches("runs/7/rerun-failed-jobs\n").count();
        assert_eq!(requests, if taken_during.is_empty() { 3 } else { 1 }, "{log}");
        assert!(
            said.ends_with("attempt 2: stop: the run is completed/success\n"),
            "{said}"
        );
    }
    Ok(())
}

#[test]
fn the_workflow_only_writes_actions_and_never_runs_the_retried_commit() -> Result<()> {
    let (_, rest) = WORKFLOW.split_once("\npermissions:\n").context("no permissions")?;
    let (granted, jobs) = rest.split_once("\n\n").context("no end of permissions")?;
    assert_eq!(granted, "  actions: write\n  checks: read\n  contents: read");
    assert!(!jobs.contains("permissions:") && !jobs.contains("secrets.") && !jobs.contains("workflow_run.head_"));
    assert!(jobs.contains("ref: ${{ github.event.repository.default_branch }}\n"));
    assert!(jobs.contains("github.event.workflow_run.event != 'pull_request'\n"));
    assert!(WORKFLOW.contains("workflows: [ci, nightly, release]\n"));
    Ok(())
}
