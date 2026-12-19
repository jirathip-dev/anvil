pub mod browse;
#[cfg(test)]
mod comment_tests;
pub mod db;
mod diff_lines;
pub mod git;
pub mod model;
pub mod protect;
pub mod search;
pub mod service;
pub mod stats;
pub mod webhook;

pub use service::AnvilService;

#[must_use]
pub fn default_forge_dir() -> std::path::PathBuf {
    home_dir().join("forge")
}

#[must_use]
pub fn default_db_path() -> std::path::PathBuf {
    home_dir().join(".local/state/anvil/anvil.db")
}

fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME").map_or_else(|| std::path::PathBuf::from("."), std::path::PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::extract_issue_refs;
    use anyhow::Result;
    use std::process::Command;

    #[test]
    fn hmac_sha256_matches_rfc_vector() {
        // RFC 4231 test case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = webhook::hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(mac, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn extract_issue_refs_reads_closing_keywords() {
        let refs = |body: &str| extract_issue_refs(body, "demo");
        assert_eq!(refs("Fixes #1"), vec![1]);
        assert_eq!(refs("closes #42."), vec![42]);
        assert_eq!(refs("Summary\n\nResolves: #7, and more"), vec![7]);
        assert_eq!(refs("FIXED #3\nCloses #4"), vec![3, 4]);
        assert_eq!(refs("see #5"), Vec::<u64>::new());
        assert_eq!(refs("prefixes #5"), Vec::<u64>::new());
        assert_eq!(refs("Fixes #abc"), Vec::<u64>::new());
        assert_eq!(refs("Fixes #0"), Vec::<u64>::new());
        assert_eq!(refs("Fixes"), Vec::<u64>::new());
        assert_eq!(refs(""), Vec::<u64>::new());
    }

    #[test]
    fn extract_issue_refs_handles_markdown_and_repo_qualified_refs() {
        let refs = |body: &str| extract_issue_refs(body, "demo");
        assert_eq!(refs("**Fixes** #12"), vec![12]);
        assert_eq!(refs("**Fixes #12**"), vec![12]);
        assert_eq!(refs("(closes #12)"), vec![12]);
        assert_eq!(refs("_Resolves_ `#8`"), vec![8]);
        assert_eq!(refs("Fixes demo#3"), vec![3]);
        assert_eq!(refs("Fixes owner/demo#3"), vec![3]);
        // A reference into another repo never links a local issue.
        assert_eq!(refs("Fixes other#3"), Vec::<u64>::new());
        assert_eq!(refs("Fixes owner/other#3"), Vec::<u64>::new());
        // Quoted text is not a closing statement.
        assert_eq!(refs("> Previously fixed #3\n\nFixes #12"), vec![12]);
        assert_eq!(refs("  > fixes #3"), Vec::<u64>::new());
    }

    /// Seed a `demo` repo with `staging` and a `feat/1` branch; returns the temp base dir and the service.
    fn seed_demo(tag: &str) -> Result<(std::path::PathBuf, AnvilService)> {
        let base = std::env::temp_dir().join(format!(
            "anvil-test-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let forge_dir = base.join("forge");
        let work = base.join("work");
        let svc = AnvilService::open_memory(forge_dir.clone())?;
        let repo = svc.create_repo("demo", "staging", "test")?;
        assert_eq!(repo.name, "demo");

        // Seed staging + feature branch in bare repo
        let bare_repo = forge_dir.join("demo.git");
        let run = |args: &[&str], dir: &std::path::Path| -> Result<()> {
            let st = Command::new("git").current_dir(dir).args(args).status()?;
            anyhow::ensure!(st.success(), "git {args:?} failed");
            Ok(())
        };
        std::fs::create_dir_all(&work)?;
        run(&["init", "-b", "staging"], &work)?;
        run(&["config", "user.name", "t"], &work)?;
        run(&["config", "user.email", "t@local"], &work)?;
        std::fs::write(work.join("a.txt"), "hello\n")?;
        run(&["add", "."], &work)?;
        run(&["commit", "-m", "init"], &work)?;
        run(&["remote", "add", "origin", &bare_repo.to_string_lossy()], &work)?;
        run(&["push", "-u", "origin", "staging"], &work)?;
        run(&["checkout", "-b", "feat/1"], &work)?;
        std::fs::write(work.join("b.txt"), "world\n")?;
        run(&["add", "."], &work)?;
        run(&["commit", "-m", "feat"], &work)?;
        run(&["push", "-u", "origin", "feat/1"], &work)?;
        Ok((base, svc))
    }

    #[test]
    fn bare_repo_issue_pr_merge_and_main_guard() -> Result<()> {
        let (base, svc) = seed_demo("merge")?;
        let issue = svc.create_issue("demo", "Add b.txt", "body", &["feat".into()], "test")?;
        assert_eq!(issue.number, 1);
        let pr = svc.create_pr("demo", Some(1), "feat/1", "staging", "Add b.txt", "", "test")?;
        assert_eq!(pr.number, 2);
        assert_eq!(svc.get_pr("demo", pr.number)?.issue, Some(1));

        let diff = svc.pr_diff("demo", pr.number)?;
        assert!(diff.contains("world"));

        let merged = svc.merge_pr("demo", pr.number, false, "test")?;
        assert_eq!(merged.state, "merged");
        assert!(merged.merge_sha.is_some());

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn update_pr_edits_title_and_body() -> Result<()> {
        let (base, svc) = seed_demo("update-pr")?;
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "Add b.txt", "Fixes #1", "test")?;

        let body = "## For humans\n\nAdds b.txt.\n";
        let edited = svc.update_pr("demo", pr.number, None, Some(body), "test")?;
        assert_eq!((edited.title.as_str(), edited.body.as_str()), ("Add b.txt", body));
        assert!(edited.updated_at >= pr.updated_at);

        let retitled = svc.update_pr("demo", pr.number, Some("Add b.txt file"), None, "test")?;
        assert_eq!(
            (retitled.title.as_str(), retitled.body.as_str()),
            ("Add b.txt file", body)
        );
        assert_eq!(svc.get_pr("demo", pr.number)?.title, "Add b.txt file");
        let events = svc.recent_events(Some("demo"), 10)?;
        assert_eq!(events.iter().filter(|e| e.kind == "pr.edited").count(), 2);

        let missing = svc.update_pr("demo", 999, Some("x"), None, "test");
        assert!(missing.is_err_and(|e| e.to_string().contains("#999 not found")));
        let empty = svc.update_pr("demo", pr.number, None, None, "test");
        assert!(empty.is_err_and(|e| e.to_string().contains("nothing to update")));
        assert_eq!(svc.get_pr("demo", pr.number)?.body, body);

        svc.merge_pr("demo", pr.number, false, "test")?;
        let merged = svc.update_pr("demo", pr.number, Some("too late"), None, "test");
        assert!(merged.is_err_and(|e| e.to_string().contains("only open PRs can be edited")));
        assert_eq!(svc.get_pr("demo", pr.number)?.title, "Add b.txt file");
        let events = svc.recent_events(Some("demo"), 20)?;
        assert_eq!(events.iter().filter(|e| e.kind == "pr.edited").count(), 2);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn create_pr_links_only_existing_issues() -> Result<()> {
        let (base, svc) = seed_demo("link")?;
        let issue = svc.create_issue("demo", "Add b.txt", "body", &[], "test")?;
        assert_eq!(issue.number, 1);
        let pr = svc.create_pr("demo", Some(1), "feat/1", "staging", "Add b.txt", "", "test")?;
        assert_eq!(svc.get_pr("demo", pr.number)?.issue, Some(1));
        // Omitted `issue` falls back to a closing keyword in the body and is persisted.
        let from_body = svc.create_pr("demo", None, "feat/1", "staging", "From body", "Closes #1", "test")?;
        assert_eq!(svc.get_pr("demo", from_body.number)?.issue, Some(1));
        // An explicit `issue` wins over the body.
        let explicit = svc.create_pr("demo", Some(1), "feat/1", "staging", "Explicit", "Fixes #9", "test")?;
        assert_eq!(svc.get_pr("demo", explicit.number)?.issue, Some(1));
        // No issue and no keyword stays unlinked.
        let unlinked = svc.create_pr("demo", None, "feat/1", "staging", "Unlinked", "see #1", "test")?;
        assert_eq!(svc.get_pr("demo", unlinked.number)?.issue, None);
        // An explicit issue that does not exist is rejected, and no PR is created.
        let err = svc.create_pr("demo", Some(999), "feat/1", "staging", "Missing", "", "test");
        assert!(err.is_err_and(|e| e.to_string().contains("#999 not found")));
        // A body keyword pointing at a PR number (not an issue) or a missing issue is dropped...
        let dangling = svc.create_pr(
            "demo",
            None,
            "feat/1",
            "staging",
            "Dangling",
            &format!("Fixes #{}", pr.number),
            "test",
        )?;
        assert_eq!(svc.get_pr("demo", dangling.number)?.issue, None);
        // ...and the first body reference that resolves wins.
        let resolved = svc.create_pr(
            "demo",
            None,
            "feat/1",
            "staging",
            "Resolved",
            "Fixes #999\nCloses #1",
            "test",
        )?;
        assert_eq!(svc.get_pr("demo", resolved.number)?.issue, Some(1));
        assert_eq!(opened_event_issue(&svc, resolved.number)?, Some(1));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    /// The `issue` carried by the `pr.opened` event for PR `number` in `demo`.
    fn opened_event_issue(svc: &AnvilService, number: u64) -> Result<Option<u64>> {
        let opened = svc
            .recent_events(Some("demo"), 50)?
            .into_iter()
            .find(|e| e.kind == "pr.opened" && e.data.get("number").and_then(serde_json::Value::as_u64) == Some(number))
            .ok_or_else(|| anyhow::anyhow!("no pr.opened event for #{number}"))?;
        Ok(opened.data.get("issue").and_then(serde_json::Value::as_u64))
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git").current_dir(dir).args(args).output()?;
        anyhow::ensure!(out.status.success(), "git {args:?} failed");
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Commit `content` to `b.txt` on the checked-out branch, push it, and return the new tip.
    fn commit_and_push(work: &std::path::Path, content: &str) -> Result<String> {
        std::fs::write(work.join("b.txt"), content)?;
        git(work, &["add", "."])?;
        git(work, &["commit", "-m", content.trim()])?;
        git(work, &["push", "-u", "origin", "HEAD"])?;
        git(work, &["rev-parse", "HEAD"])
    }

    fn sync_events(svc: &AnvilService) -> Result<Vec<model::ForgeEvent>> {
        let events = svc.recent_events(Some("demo"), 100)?;
        Ok(events.into_iter().filter(|e| e.kind == "pr.synchronize").collect())
    }

    #[test]
    fn pr_head_sha_follows_direct_push_and_emits_synchronize() -> Result<()> {
        let base = std::env::temp_dir().join(format!("anvil-test-sync-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let (forge_dir, work) = (base.join("forge"), base.join("work"));
        let svc = AnvilService::open_memory(forge_dir.clone())?;
        svc.create_repo("demo", "staging", "test")?;
        std::fs::create_dir_all(&work)?;
        // Filesystem remote, like drover worktrees: no anvil code sees these pushes.
        let bare_repo = forge_dir.join("demo.git");
        for args in [
            &["init", "-b", "staging"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@local"],
            &["remote", "add", "origin", &bare_repo.to_string_lossy()],
        ] {
            git(&work, args)?;
        }
        commit_and_push(&work, "base\n")?;
        git(&work, &["checkout", "-b", "feat/1"])?;
        let first = commit_and_push(&work, "v1\n")?;
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "feat", "", "test")?;
        assert_eq!(pr.head_sha, first);

        // A read resolves the live tip and fires exactly one pr.synchronize, however often it is read.
        let second = commit_and_push(&work, "v2\n")?;
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, second);
        let listed = svc.list_prs("demo", true)?;
        assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(second.as_str()));
        let events = sync_events(&svc)?;
        assert_eq!(events.len(), 1);
        let data = &events.first().ok_or_else(|| anyhow::anyhow!("no pr.synchronize"))?.data;
        assert_eq!(data.get("before").and_then(|v| v.as_str()), Some(first.as_str()));
        assert_eq!(data.get("sha").and_then(|v| v.as_str()), Some(second.as_str()));

        // The post-push sweep reports the moved PR once.
        let third = commit_and_push(&work, "v3\n")?;
        let moved = svc.sync_pr_heads("demo", "git-push")?;
        assert_eq!(moved.first().map(|p| p.head_sha.as_str()), Some(third.as_str()));
        assert_eq!(svc.sync_pr_heads("demo", "git-push")?.len(), 0);
        assert_eq!(sync_events(&svc)?.len(), 2);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }
}
