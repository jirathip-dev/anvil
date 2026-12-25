use crate::pr_draft_race::{anvil_cmd, seeded};
use crate::support::stdout;
use anyhow::Result;

#[test]
fn pr_close_and_reopen_change_the_state_until_the_pr_is_merged() -> Result<()> {
    let (root, _bare, db) = seeded("close-reopen")?;
    let run = |action: &str| anvil_cmd(None, &root.0, &db, &["pr", action, "demo", "1"]).output();
    for (action, state) in [("close", "closed"), ("reopen", "open"), ("merge", "merged")] {
        let pr: serde_json::Value = serde_json::from_str(&stdout(action, &run(action)?)?)?;
        assert_eq!(pr.get("state"), Some(&serde_json::json!(state)));
    }
    for action in ["close", "reopen"] {
        let out = run(action)?;
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "pr {action} must refuse a merged PR");
        assert!(err.contains("is merged; it cannot be closed or reopened"), "{err}");
    }
    Ok(())
}
