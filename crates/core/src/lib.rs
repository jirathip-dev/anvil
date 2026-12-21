pub mod browse;
#[cfg(test)]
mod comment_tests;
pub mod db;
mod diff_lines;
pub mod git;
pub mod model;
mod promotion;
pub mod protect;
pub mod search;
pub mod service;
pub mod stats;
pub mod webhook;

pub use service::{AnvilService, DraftMergeError, PrLockBusyError};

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
        let pr = svc.create_pr("demo", Some(1), "feat/1", "staging", "Add b.txt", "", false, "test")?;
        assert_eq!(pr.number, 2);
        assert!(!pr.draft);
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
        let pr = svc.create_pr(
            "demo",
            None,
            "feat/1",
            "staging",
            "Add b.txt",
            "Fixes #1",
            false,
            "test",
        )?;

        let body = "## For humans\n\nAdds b.txt.\n";
        let edited = svc.update_pr("demo", pr.number, None, Some(body), None, "test")?;
        assert_eq!((edited.title.as_str(), edited.body.as_str()), ("Add b.txt", body));
        assert!(edited.updated_at >= pr.updated_at);

        let retitled = svc.update_pr("demo", pr.number, Some("Add b.txt file"), None, None, "test")?;
        assert_eq!(
            (retitled.title.as_str(), retitled.body.as_str()),
            ("Add b.txt file", body)
        );
        assert_eq!(svc.get_pr("demo", pr.number)?.title, "Add b.txt file");
        let events = svc.recent_events(Some("demo"), 10)?;
        assert_eq!(events.iter().filter(|e| e.kind == "pr.edited").count(), 2);

        let missing = svc.update_pr("demo", 999, Some("x"), None, None, "test");
        assert!(missing.is_err_and(|e| e.to_string().contains("#999 not found")));
        let empty = svc.update_pr("demo", pr.number, None, None, None, "test");
        assert!(empty.is_err_and(|e| e.to_string().contains("nothing to update")));
        assert_eq!(svc.get_pr("demo", pr.number)?.body, body);

        svc.merge_pr("demo", pr.number, false, "test")?;
        let merged = svc.update_pr("demo", pr.number, Some("too late"), None, None, "test");
        assert!(merged.is_err_and(|e| e.to_string().contains("only open PRs can be edited")));
        assert_eq!(svc.get_pr("demo", pr.number)?.title, "Add b.txt file");
        let events = svc.recent_events(Some("demo"), 20)?;
        assert_eq!(events.iter().filter(|e| e.kind == "pr.edited").count(), 2);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn draft_pr_create_toggle_and_block_merge() -> Result<()> {
        let (base, svc) = seed_demo("draft-pr")?;
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "WIP", "", true, "test")?;
        assert!(pr.draft);
        assert!(svc.get_pr("demo", pr.number)?.draft);
        assert_eq!(svc.list_prs("demo", true)?.first().map(|p| p.draft), Some(true));

        let err = svc.merge_pr("demo", pr.number, false, "test");
        assert!(err.is_err_and(|e| e.is::<DraftMergeError>() && e.to_string() == "cannot merge a draft pull request"));
        assert_eq!(svc.get_pr("demo", pr.number)?.state, "open");

        let ready = svc.update_pr("demo", pr.number, None, None, Some(false), "test")?;
        assert!(!ready.draft);
        assert_eq!(ready.title, "WIP");

        let drafted_again = svc.update_pr("demo", pr.number, None, None, Some(true), "test")?;
        assert!(drafted_again.draft);
        assert!(svc
            .merge_pr("demo", pr.number, false, "test")
            .is_err_and(|e| e.is::<DraftMergeError>()));

        svc.update_pr("demo", pr.number, None, None, Some(false), "test")?;
        let merged = svc.merge_pr("demo", pr.number, false, "test")?;
        assert_eq!(merged.state, "merged");
        assert!(!merged.draft);
        assert!(svc
            .update_pr("demo", pr.number, None, None, Some(true), "test")
            .is_err_and(|e| e.to_string().contains("only open PRs can be edited")));

        let events = svc.recent_events(Some("demo"), 20)?;
        let draft_events: Vec<(String, Option<bool>)> = events
            .into_iter()
            .filter(|e| matches!(e.kind.as_str(), "pr.opened" | "pr.edited"))
            .map(|e| (e.kind, e.data.get("draft").and_then(serde_json::Value::as_bool)))
            .collect();
        assert_eq!(
            draft_events,
            vec![
                ("pr.edited".into(), Some(false)),
                ("pr.edited".into(), Some(true)),
                ("pr.edited".into(), Some(false)),
                ("pr.opened".into(), Some(true)),
            ]
        );

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn create_pr_links_only_existing_issues() -> Result<()> {
        let (base, svc) = seed_demo("link")?;
        let issue = svc.create_issue("demo", "Add b.txt", "body", &[], "test")?;
        assert_eq!(issue.number, 1);
        let pr = svc.create_pr("demo", Some(1), "feat/1", "staging", "Add b.txt", "", false, "test")?;
        assert_eq!(svc.get_pr("demo", pr.number)?.issue, Some(1));
        // Omitted `issue` falls back to a closing keyword in the body and is persisted.
        let from_body = svc.create_pr(
            "demo",
            None,
            "feat/1",
            "staging",
            "From body",
            "Closes #1",
            false,
            "test",
        )?;
        assert_eq!(svc.get_pr("demo", from_body.number)?.issue, Some(1));
        // An explicit `issue` wins over the body.
        let explicit = svc.create_pr(
            "demo",
            Some(1),
            "feat/1",
            "staging",
            "Explicit",
            "Fixes #9",
            false,
            "test",
        )?;
        assert_eq!(svc.get_pr("demo", explicit.number)?.issue, Some(1));
        // No issue and no keyword stays unlinked.
        let unlinked = svc.create_pr("demo", None, "feat/1", "staging", "Unlinked", "see #1", false, "test")?;
        assert_eq!(svc.get_pr("demo", unlinked.number)?.issue, None);
        // An explicit issue that does not exist is rejected, and no PR is created.
        let err = svc.create_pr("demo", Some(999), "feat/1", "staging", "Missing", "", false, "test");
        assert!(err.is_err_and(|e| e.to_string().contains("#999 not found")));
        // A body keyword pointing at a PR number (not an issue) or a missing issue is dropped...
        let dangling = svc.create_pr(
            "demo",
            None,
            "feat/1",
            "staging",
            "Dangling",
            &format!("Fixes #{}", pr.number),
            false,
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
            false,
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
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "feat", "", false, "test")?;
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

    #[test]
    fn list_repos_returns_grouped_open_counts_and_branches_without_git_forks() -> Result<()> {
        let base = std::env::temp_dir().join(format!("anvil-test-list-repos-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let forge_dir = base.join("forge");
        let svc = AnvilService::open_memory(forge_dir.clone())?;

        svc.create_repo("alpha", "main", "test")?;
        svc.create_repo("beta", "staging", "test")?;
        svc.create_repo("empty", "main", "test")?;

        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        std::fs::write(forge_dir.join("alpha.git/refs/heads/main"), format!("{sha}\n"))?;
        std::fs::write(forge_dir.join("beta.git/refs/heads/staging"), format!("{sha}\n"))?;
        std::fs::create_dir_all(forge_dir.join("beta.git/refs/heads/feat"))?;
        std::fs::write(forge_dir.join("beta.git/refs/heads/feat/one"), format!("{sha}\n"))?;

        // alpha: 2 open issues, 1 closed issue, 1 open PR
        let _ = svc.create_issue("alpha", "i1", "", &[], "test")?;
        let _ = svc.create_issue("alpha", "i2", "", &[], "test")?;
        let closed_i = svc.create_issue("alpha", "i3", "", &[], "test")?;
        let _ = svc.update_issue("alpha", closed_i.number, None, None, Some("closed"), None, "test")?;
        let _ = svc.create_pr("alpha", None, "main", "main", "p1", "", false, "test")?;

        // beta: 0 open issues, 2 open PRs
        let _ = svc.create_pr("beta", None, "feat/one", "staging", "p1", "", false, "test")?;
        let _ = svc.create_pr("beta", None, "feat/one", "staging", "p2", "", false, "test")?;

        let repos = svc.list_repos()?;
        assert_eq!(repos.len(), 3);

        let alpha = repos
            .iter()
            .find(|r| r.name == "alpha")
            .ok_or_else(|| anyhow::anyhow!("missing alpha"))?;
        assert_eq!(alpha.default_branch, "main");
        assert_eq!(alpha.branches, vec!["main"]);
        assert_eq!((alpha.open_issues, alpha.open_prs), (2, 1));

        let beta = repos
            .iter()
            .find(|r| r.name == "beta")
            .ok_or_else(|| anyhow::anyhow!("missing beta"))?;
        assert_eq!(beta.default_branch, "staging");
        assert_eq!(beta.branches, vec!["feat/one", "staging"]);
        assert_eq!((beta.open_issues, beta.open_prs), (0, 2));

        let empty = repos
            .iter()
            .find(|r| r.name == "empty")
            .ok_or_else(|| anyhow::anyhow!("missing empty"))?;
        assert_eq!(empty.default_branch, "main");
        assert_eq!(empty.branches, Vec::<String>::new());
        assert_eq!((empty.open_issues, empty.open_prs), (0, 0));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn list_prs_single_pass_refreshes_only_moved_open_prs() -> Result<()> {
        let root = std::env::temp_dir().join(format!("anvil-test-list-prs-pass-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let forge_dir = root.join("forge");
        let svc = AnvilService::open_memory(forge_dir.clone())?;
        svc.create_repo("demo", "staging", "test")?;

        let repo_dir = forge_dir.join("demo.git");
        std::fs::create_dir_all(repo_dir.join("refs/heads/feat"))?;
        let (base_sha, old_sha, new_sha, steady_sha, del_sha) = (
            "1111111111111111111111111111111111111111",
            "2222222222222222222222222222222222222222",
            "3333333333333333333333333333333333333333",
            "4444444444444444444444444444444444444444",
            "5555555555555555555555555555555555555555",
        );
        std::fs::write(
            repo_dir.join("packed-refs"),
            format!(
                "# pack-refs with: peeled\n{base_sha} refs/heads/staging\n\
                 {old_sha} refs/heads/feat/moved\n{steady_sha} refs/heads/feat/steady\n"
            ),
        )?;
        std::fs::write(repo_dir.join("refs/heads/feat/deleted"), format!("{del_sha}\n"))?;

        let pr_moved = svc.create_pr("demo", None, "feat/moved", "staging", "moved", "", false, "test")?;
        let pr_steady = svc.create_pr("demo", None, "feat/steady", "staging", "steady", "", false, "test")?;
        let pr_deleted = svc.create_pr("demo", None, "feat/deleted", "staging", "deleted", "", false, "test")?;

        std::fs::write(repo_dir.join("refs/heads/feat/moved"), format!("{new_sha}\n"))?;
        std::fs::remove_file(repo_dir.join("refs/heads/feat/deleted"))?;

        let listed = svc.list_prs("demo", true)?;
        let sha_of = |n: u64| listed.iter().find(|p| p.number == n).map(|p| p.head_sha.as_str());
        assert_eq!(sha_of(pr_moved.number), Some(new_sha));
        assert_eq!(sha_of(pr_steady.number), Some(steady_sha));
        assert_eq!(sha_of(pr_deleted.number), Some(del_sha));

        let events = sync_events(&svc)?;
        assert_eq!(events.len(), 1);
        let data = &events.first().ok_or_else(|| anyhow::anyhow!("no pr.synchronize"))?.data;
        assert_eq!(
            data.get("number").and_then(serde_json::Value::as_u64),
            Some(pr_moved.number)
        );
        assert_eq!(data.get("before").and_then(serde_json::Value::as_str), Some(old_sha));
        assert_eq!(data.get("sha").and_then(serde_json::Value::as_str), Some(new_sha));

        assert_eq!(svc.list_prs("demo", true)?.len(), 3);
        assert_eq!(sync_events(&svc)?.len(), 1);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn list_prs_and_list_repos_handle_lock_branch_non_utf8_packed_refs_and_head_chains() -> Result<()> {
        let root = std::env::temp_dir().join(format!("anvil-test-ref-edge-cases-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let forge_dir = root.join("forge");
        let svc = AnvilService::open_memory(forge_dir.clone())?;
        svc.create_repo("demo", "staging", "test")?;

        let repo_dir = forge_dir.join("demo.git");
        let (base_sha, stale_packed_sha, current_sha, newer_sha) = (
            "1111111111111111111111111111111111111111",
            "2222222222222222222222222222222222222222",
            "3333333333333333333333333333333333333333",
            "4444444444444444444444444444444444444444",
        );

        // Chained symbolic HEAD: HEAD -> refs/heads/alias -> refs/heads/staging.
        std::fs::write(repo_dir.join("refs/heads/alias"), "ref: refs/heads/staging\n")?;
        std::fs::write(repo_dir.join("HEAD"), "ref: refs/heads/alias\n")?;

        // packed-refs has staging, stale packed build.LOCK, and a non-UTF-8 tag row.
        let mut packed = Vec::new();
        packed.extend_from_slice(format!("# pack-refs with: peeled\n{base_sha} refs/heads/staging\n").as_bytes());
        packed.extend_from_slice(format!("{stale_packed_sha} refs/heads/build.LOCK\n").as_bytes());
        packed.extend_from_slice(format!("{base_sha} refs/tags/bad").as_bytes());
        packed.extend_from_slice(b"\xff\n");
        std::fs::write(repo_dir.join("packed-refs"), &packed)?;

        // Loose build.LOCK overrides the stale packed SHA.
        std::fs::write(repo_dir.join("refs/heads/build.LOCK"), format!("{current_sha}\n"))?;

        let pr = svc.create_pr(
            "demo",
            None,
            "build.LOCK",
            "staging",
            "lock branch PR",
            "",
            false,
            "test",
        )?;
        assert_eq!(pr.head_sha, current_sha);

        // list_prs must NOT revert build.LOCK to stale_packed_sha.
        let listed = svc.list_prs("demo", true)?;
        let found = listed
            .iter()
            .find(|p| p.number == pr.number)
            .ok_or_else(|| anyhow::anyhow!("missing PR"))?;
        assert_eq!(found.head_sha, current_sha);
        assert_eq!(sync_events(&svc)?.len(), 0);

        // Advance loose build.LOCK and verify bulk refresh still works despite non-UTF-8 packed-refs.
        std::fs::write(repo_dir.join("refs/heads/build.LOCK"), format!("{newer_sha}\n"))?;
        let refreshed = svc.list_prs("demo", true)?;
        let found = refreshed
            .iter()
            .find(|p| p.number == pr.number)
            .ok_or_else(|| anyhow::anyhow!("missing PR"))?;
        assert_eq!(found.head_sha, newer_sha);
        assert_eq!(sync_events(&svc)?.len(), 1);

        // list_repos must resolve chained HEAD to staging and keep all valid branches.
        let repos = svc.list_repos()?;
        let demo = repos
            .iter()
            .find(|r| r.name == "demo")
            .ok_or_else(|| anyhow::anyhow!("missing demo"))?;
        assert_eq!(demo.default_branch, "staging");
        assert_eq!(demo.branches, vec!["alias", "build.LOCK", "staging"]);

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn list_prs_and_get_pr_preserve_stored_sha_on_unreadable_loose_ref() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let (base, svc) = seed_demo("unreadable-loose-pr")?;
        let work = base.join("work");
        let repo_dir = base.join("forge/demo.git");

        // Pack feat/1 at v1, then push v2 as a loose ref and open a PR at v2.
        let v1 = git(&work, &["rev-parse", "HEAD"])?;
        git(&repo_dir, &["pack-refs", "--all"])?;
        let v2 = commit_and_push(&work, "v2\n")?;
        assert_ne!(v1, v2);
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "feat", "", false, "test")?;
        assert_eq!(pr.head_sha, v2);

        let loose = repo_dir.join("refs/heads/feat/1");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o000))?;
        let check = (|| -> Result<()> {
            if std::fs::read(&loose).is_ok() {
                return Ok(());
            }
            let listed = svc.list_prs("demo", true)?;
            assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(v2.as_str()));
            assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v2);
            assert_eq!(svc.sync_pr_heads("demo", "git-push")?.len(), 0);
            assert_eq!(sync_events(&svc)?.len(), 0);
            assert!(svc
                .create_pr("demo", None, "feat/1", "staging", "dup", "", false, "test")
                .is_err());
            Ok(())
        })();
        drop(std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)));
        check?;

        // Once readable again, subsequent pushes still sync normally.
        let v3 = commit_and_push(&work, "v3\n")?;
        let refreshed = svc.list_prs("demo", true)?;
        assert_eq!(refreshed.first().map(|p| p.head_sha.as_str()), Some(v3.as_str()));
        assert_eq!(sync_events(&svc)?.len(), 1);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn reftable_repo_supports_list_repos_create_pr_and_pr_sync() -> Result<()> {
        let (base, svc) = seed_demo("reftable-svc")?;
        let work = base.join("work");
        let repo_dir = base.join("forge/demo.git");
        let v1 = git(&work, &["rev-parse", "HEAD"])?;

        if git(&repo_dir, &["refs", "migrate", "--ref-format=reftable"]).is_err() {
            // Host git predates `git refs migrate --ref-format=reftable` (Git < 2.45).
            drop(std::fs::remove_dir_all(&base));
            return Ok(());
        }

        let repos = svc.list_repos()?;
        let demo = repos
            .iter()
            .find(|r| r.name == "demo")
            .ok_or_else(|| anyhow::anyhow!("missing demo"))?;
        assert_eq!(demo.default_branch, "staging");
        assert_eq!(demo.branches, vec!["feat/1", "staging"]);

        let pr = svc.create_pr("demo", None, "feat/1", "staging", "reftable PR", "", false, "test")?;
        assert_eq!(pr.head_sha, v1);

        let v2 = commit_and_push(&work, "v2\n")?;
        assert_ne!(v1, v2);
        let listed = svc.list_prs("demo", true)?;
        assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(v2.as_str()));
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v2);
        assert_eq!(sync_events(&svc)?.len(), 1);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn pr_sync_and_list_prs_match_get_pr_on_case_insensitive_fs() -> Result<()> {
        let (base, svc) = seed_demo("case-insensitive-sync")?;
        let repo_dir = base.join("forge/demo.git");
        let work = base.join("work");
        let v1 = git(&work, &["rev-parse", "HEAD"])?;
        let v2 = commit_and_push(&work, "v2\n")?;
        let v3 = commit_and_push(&work, "v3\n")?;
        let v4 = commit_and_push(&work, "v4\n")?;

        git(&repo_dir, &["update-ref", "refs/heads/Topic", &v1])?;
        if std::fs::read(repo_dir.join("refs/heads/topic")).is_err() {
            // Case-sensitive filesystem: `topic` is distinct from `Topic` and must not resolve.
            assert!(svc
                .create_pr("demo", None, "topic", "staging", "t", "", false, "test")
                .is_err());
            drop(std::fs::remove_dir_all(&base));
            return Ok(());
        }

        // Case-insensitive FS: PR created with `topic` against loose `Topic` must sync everywhere.
        let pr = svc.create_pr("demo", None, "topic", "staging", "case", "", false, "test")?;
        assert_eq!(pr.head_sha, v1);

        git(&repo_dir, &["update-ref", "refs/heads/Topic", &v2])?;
        let moved = svc.sync_pr_heads("demo", "test")?;
        assert_eq!(moved.len(), 1);
        assert_eq!(moved.first().map(|p| p.head_sha.as_str()), Some(v2.as_str()));
        assert_eq!(
            svc.list_prs("demo", true)?.first().map(|p| p.head_sha.as_str()),
            Some(v2.as_str())
        );
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v2);

        // `list_prs` called before `sync_pr_heads`/`get_pr` must also pick up loose `Topic` updates.
        git(&repo_dir, &["update-ref", "refs/heads/Topic", &v3])?;
        assert_eq!(
            svc.list_prs("demo", true)?.first().map(|p| p.head_sha.as_str()),
            Some(v3.as_str())
        );
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v3);
        assert_eq!(svc.sync_pr_heads("demo", "test")?.len(), 0);

        // Packed `Topic` at v3 overridden by loose `topic` at v4: PR on `Topic` must see v4, not v3.
        git(&repo_dir, &["pack-refs", "--all"])?;
        let pr_upper = svc.create_pr("demo", None, "Topic", "staging", "upper", "", false, "test")?;
        git(&repo_dir, &["update-ref", "refs/heads/topic", &v4])?;
        let listed = svc.list_prs("demo", true)?;
        let upper_sha = listed
            .iter()
            .find(|p| p.number == pr_upper.number)
            .map(|p| p.head_sha.as_str());
        assert_eq!(upper_sha, Some(v4.as_str()));
        assert_eq!(svc.get_pr("demo", pr_upper.number)?.head_sha, v4);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    fn build_commit_chain(repo_dir: &std::path::Path, head_sha: String, count: u32) -> Result<Vec<String>> {
        let tree = git(repo_dir, &["rev-parse", "refs/heads/feat/1^{tree}"])?;
        let mut shas = vec![head_sha];
        for step in 1..=count {
            let parent = shas.last().ok_or_else(|| anyhow::anyhow!("missing parent"))?.clone();
            let sha = git(
                repo_dir,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@local",
                    "commit-tree",
                    &tree,
                    "-p",
                    &parent,
                    "-m",
                    &format!("step-{step}"),
                ],
            )?;
            shas.push(sha);
        }
        Ok(shas)
    }

    #[test]
    fn concurrent_pack_refs_never_regresses_pr_head_sha_or_emits_stale_sync() -> Result<()> {
        let (base, svc) = seed_demo("concurrent-pack-svc")?;
        let repo_dir = base.join("forge/demo.git");
        let head = git(&base.join("work"), &["rev-parse", "HEAD"])?;
        let shas = build_commit_chain(&repo_dir, head, 16)?;

        let pr = svc.create_pr("demo", None, "feat/1", "staging", "race", "", false, "test")?;
        let (writer_dir, writer_shas) = (repo_dir.clone(), shas.clone());
        let writer = std::thread::spawn(move || -> Result<()> {
            for sha in writer_shas.iter().skip(1) {
                git(&writer_dir, &["update-ref", "refs/heads/feat/1", sha])?;
                git(&writer_dir, &["pack-refs", "--all"])?;
            }
            Ok(())
        });

        let sha_index = |sha: &str| shas.iter().position(|s| s == sha);
        let mut max_idx = 0_usize;
        let mut poll_err = None;
        while !writer.is_finished() {
            let step = svc.list_prs("demo", true).and_then(|listed| {
                for listed_pr in listed {
                    let idx = sha_index(&listed_pr.head_sha).ok_or_else(|| anyhow::anyhow!("unknown sha"))?;
                    anyhow::ensure!(idx >= max_idx, "head_sha regressed from {max_idx} to {idx}");
                    max_idx = idx;
                }
                let _ = svc.sync_pr_heads("demo", "git-push")?;
                Ok(())
            });
            if let Err(err) = step {
                poll_err = Some(err);
                break;
            }
        }
        writer.join().map_err(|_| anyhow::anyhow!("writer thread panicked"))??;
        if let Some(err) = poll_err {
            return Err(err);
        }

        let last = shas.last().ok_or_else(|| anyhow::anyhow!("missing final sha"))?;
        let listed = svc.list_prs("demo", true)?;
        assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(last.as_str()));
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, *last);
        for ev in sync_events(&svc)? {
            let before = ev.data.get("before").and_then(|v| v.as_str()).and_then(sha_index);
            let after = ev.data.get("sha").and_then(|v| v.as_str()).and_then(sha_index);
            assert!(before < after, "stale backwards pr.synchronize event: {ev:?}");
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn reftable_pr_creation_rejects_revision_expressions_and_syncs_exact_branch() -> Result<()> {
        let (base, svc) = seed_demo("reftable-pr-exact")?;
        let repo_dir = base.join("forge/demo.git");
        let work = base.join("work");
        let v1 = git(&work, &["rev-parse", "HEAD"])?;
        let v2 = commit_and_push(&work, "v2\n")?;
        assert_ne!(v1, v2);

        if git(&repo_dir, &["refs", "migrate", "--ref-format=reftable"]).is_err() {
            drop(std::fs::remove_dir_all(&base));
            return Ok(());
        }

        assert!(svc
            .create_pr("demo", None, "feat/1~1", "staging", "bad-expr", "", false, "test")
            .is_err());

        let pr = svc.create_pr("demo", None, "feat/1", "staging", "exact", "", false, "test")?;
        assert_eq!(pr.head_sha, v2);

        let v3 = commit_and_push(&work, "v3\n")?;
        let listed = svc.list_prs("demo", true)?;
        assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(v3.as_str()));
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v3);
        assert_eq!(svc.sync_pr_heads("demo", "git-push")?.len(), 0);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn invalid_64_char_loose_ref_never_overwrites_stored_pr_head() -> Result<()> {
        let (base, svc) = seed_demo("sha1-invalid-pr-head")?;
        let repo_dir = base.join("forge/demo.git");
        let v1 = git(&base.join("work"), &["rev-parse", "HEAD"])?;

        let pr = svc.create_pr("demo", None, "feat/1", "staging", "keep-valid", "", false, "test")?;
        assert_eq!(pr.head_sha, v1);

        let bogus_64 = format!("{:064x}", 1_u8);
        std::fs::write(repo_dir.join("refs/heads/feat/1"), format!("{bogus_64}\n"))?;
        std::fs::write(repo_dir.join("refs/heads/invalid64"), format!("{bogus_64}\n"))?;

        assert!(svc
            .create_pr("demo", None, "invalid64", "staging", "bad", "", false, "test")
            .is_err());
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v1);
        assert_eq!(
            svc.list_prs("demo", true)?.first().map(|p| p.head_sha.as_str()),
            Some(v1.as_str())
        );
        assert_eq!(svc.sync_pr_heads("demo", "git-push")?.len(), 0);
        assert_eq!(sync_events(&svc)?.len(), 0);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn pr_creation_and_refresh_preserve_unicode_whitespace_in_symref_targets() -> Result<()> {
        let (base, svc) = seed_demo("symref-nbsp-pr")?;
        let repo_dir = base.join("forge/demo.git");
        let work = base.join("work");
        let v1 = git(&work, &["rev-parse", "HEAD"])?;
        let v2 = commit_and_push(&work, "v2\n")?;
        let nbsp_ref = "refs/heads/dev\u{00A0}";

        let _ = git(&repo_dir, &["update-ref", "refs/heads/dev", &v1])?;
        let _ = git(&repo_dir, &["update-ref", nbsp_ref, &v2])?;
        let _ = git(&repo_dir, &["symbolic-ref", "refs/heads/topic", nbsp_ref])?;

        let pr = svc.create_pr("demo", None, "topic", "staging", "nbsp symref", "", false, "test")?;
        assert_eq!(pr.head_sha, v2);
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v2);

        let v3 = commit_and_push(&work, "v3\n")?;
        let _ = git(&repo_dir, &["update-ref", nbsp_ref, &v3])?;
        let listed = svc.list_prs("demo", true)?;
        assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(v3.as_str()));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn list_prs_and_sync_refresh_loose_heads_when_packed_refs_is_unreadable() -> Result<()> {
        let (base, svc) = seed_demo("unreadable-packed-pr-ls")?;
        let repo_dir = base.join("forge/demo.git");
        let work = base.join("work");
        let v1 = git(&work, &["rev-parse", "HEAD"])?;
        let v2 = commit_and_push(&work, "v2\n")?;
        let v3 = commit_and_push(&work, "v3\n")?;

        let _ = git(&repo_dir, &["update-ref", "refs/heads/feature", &v1])?;
        let _ = git(&repo_dir, &["update-ref", "refs/heads/other", &v1])?;
        let pr_feat = svc.create_pr("demo", None, "feature", "staging", "feat", "", false, "test")?;
        let pr_other = svc.create_pr("demo", None, "other", "staging", "other", "", false, "test")?;

        let _ = git(&repo_dir, &["update-ref", "-d", "refs/heads/other"])?;
        let _ = git(&repo_dir, &["update-ref", "refs/heads/feature", &v2])?;
        let packed_path = repo_dir.join("packed-refs");
        drop(std::fs::remove_file(&packed_path));
        std::fs::create_dir(&packed_path)?;

        let listed = svc.list_prs("demo", true)?;
        let sha_of = |n: u64| listed.iter().find(|p| p.number == n).map(|p| p.head_sha.as_str());
        assert_eq!(sha_of(pr_feat.number), Some(v2.as_str()));
        assert_eq!(sha_of(pr_other.number), Some(v1.as_str()));
        assert_eq!(svc.get_pr("demo", pr_feat.number)?.head_sha, v2);

        std::fs::write(repo_dir.join("refs/heads/feature"), format!("{v3}\n"))?;
        let moved = svc.sync_pr_heads("demo", "git-push")?;
        assert_eq!(moved.len(), 1);
        assert_eq!(moved.first().map(|p| p.head_sha.as_str()), Some(v3.as_str()));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn service_handles_prefer_symlink_refs_and_rejects_deep_symref_chains() -> Result<()> {
        let (base, svc) = seed_demo("symlink-and-depth-service")?;
        let repo_dir = base.join("forge/demo.git");
        let work = base.join("work");
        let v1 = git(&work, &["rev-parse", "HEAD"])?;
        let v2 = commit_and_push(&work, "v2\n")?;
        let v3 = commit_and_push(&work, "v3\n")?;

        let _ = git(&repo_dir, &["update-ref", "refs/heads/staging", &v2])?;
        let _ = git(&repo_dir, &["update-ref", "refs/heads/refs/heads/staging", &v1])?;
        let _ = git(&repo_dir, &["config", "core.preferSymlinkRefs", "true"])?;
        let _ = git(&repo_dir, &["symbolic-ref", "HEAD", "refs/heads/staging"])?;
        let _ = git(&repo_dir, &["symbolic-ref", "refs/heads/topic", "refs/heads/staging"])?;

        let repos = svc.list_repos()?;
        assert_eq!(repos.first().map(|r| r.default_branch.as_str()), Some("staging"));
        let pr = svc.create_pr("demo", None, "topic", "main", "symlink topic", "", false, "test")?;
        assert_eq!(pr.head_sha, v2);
        let _ = git(&repo_dir, &["update-ref", "refs/heads/staging", &v3])?;
        let listed = svc.list_prs("demo", true)?;
        assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(v3.as_str()));

        // A 4-hop chain resolves; 5-hop and 6-hop chains must be rejected just like Git.
        let _ = git(&repo_dir, &["config", "core.preferSymlinkRefs", "false"])?;
        let _ = git(&repo_dir, &["symbolic-ref", "refs/heads/a1", "refs/heads/staging"])?;
        for i in 2..=6 {
            let _ = git(
                &repo_dir,
                &[
                    "symbolic-ref",
                    &format!("refs/heads/a{i}"),
                    &format!("refs/heads/a{}", i - 1),
                ],
            )?;
        }
        assert!(svc
            .create_pr("demo", None, "a6", "main", "too deep 6", "", false, "test")
            .is_err());
        assert!(svc
            .create_pr("demo", None, "a5", "main", "too deep 5", "", false, "test")
            .is_err());
        let ok_pr = svc.create_pr("demo", None, "a4", "main", "depth 4 ok", "", false, "test")?;
        assert_eq!(ok_pr.head_sha, v3);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[test]
    fn service_resolves_non_utf8_symref_rejects_invalid_branches_and_parses_hex_repo_version() -> Result<()> {
        let (base, svc) = seed_demo("round8-service-repro")?;
        let repo_dir = base.join("forge/demo.git");
        let work = base.join("work");
        let v1 = git(&work, &["rev-parse", "HEAD"])?;
        let v2 = commit_and_push(&work, "v2\n")?;
        assert_ne!(v1, v2);

        // Finding 1: PR on `topic` must refresh from v1 to v2 when `topic` becomes a symref to a
        // packed non-UTF-8 branch (`refs/heads/bad\xff`).
        let _ = git(&repo_dir, &["update-ref", "refs/heads/topic", &v1])?;
        let pr = svc.create_pr("demo", None, "topic", "staging", "non-utf8 symref", "", false, "test")?;
        assert_eq!(pr.head_sha, v1);

        let mut packed = std::fs::read(repo_dir.join("packed-refs")).unwrap_or_default();
        packed.extend_from_slice(v2.as_bytes());
        packed.extend_from_slice(b" refs/heads/bad\xff\n");
        std::fs::write(repo_dir.join("packed-refs"), packed)?;
        std::fs::write(repo_dir.join("refs/heads/topic"), b"ref: refs/heads/bad\xff\n")?;

        let listed = svc.list_prs("demo", true)?;
        assert_eq!(listed.first().map(|p| p.head_sha.as_str()), Some(v2.as_str()));
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, v2);

        // Finding 2: invalid branch names like `.topic` must not be listed or accepted for PRs.
        std::fs::write(repo_dir.join("refs/heads/.topic"), format!("{v2}\n"))?;
        let repos = svc.list_repos()?;
        let demo = repos.first().ok_or_else(|| anyhow::anyhow!("expected demo"))?;
        assert!(!demo.branches.iter().any(|b| b == ".topic"));
        assert!(svc
            .create_pr("demo", None, ".topic", "staging", "invalid branch", "", false, "test")
            .is_err());

        // Finding 3: Git-accepted `core.repositoryformatversion = 0x0` must preserve default_branch,
        // branch listings, and PR creation.
        let _ = git(&repo_dir, &["symbolic-ref", "HEAD", "refs/heads/staging"])?;
        std::fs::write(
            repo_dir.join("config"),
            "[core]\n\trepositoryformatversion = 0x0\n\tfilemode = true\n\tbare = true\n",
        )?;
        let repos_hex = svc.list_repos()?;
        let demo_hex = repos_hex.first().ok_or_else(|| anyhow::anyhow!("expected demo"))?;
        assert_eq!(demo_hex.default_branch, "staging");
        assert!(demo_hex.branches.iter().any(|b| b == "staging"));
        assert!(demo_hex.branches.iter().any(|b| b == "topic"));
        let hex_pr = svc.create_pr("demo", None, "topic", "staging", "hex version", "", false, "test")?;
        assert_eq!(hex_pr.head_sha, v2);

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    fn seed_sha256_forge(
        root: &std::path::Path,
        repo_name: &str,
        transform: impl FnOnce(Vec<u8>) -> Vec<u8>,
    ) -> Result<(std::path::PathBuf, String)> {
        let forge = root.join("forge");
        std::fs::create_dir_all(&forge)?;
        let bare_name = format!("{repo_name}.git");
        let bare = forge.join(&bare_name);
        let _ = git(
            &forge,
            &[
                "init",
                "-q",
                "--bare",
                "--object-format=sha256",
                "-b",
                "staging",
                &bare_name,
            ],
        )?;
        let config = transform(std::fs::read(bare.join("config"))?);
        std::fs::write(bare.join("config"), config)?;

        let work = root.join("work");
        let _ = git(root, &["clone", "-q", &bare.to_string_lossy(), "work"])?;
        let _ = git(&work, &["config", "user.name", "Test"])?;
        let _ = git(&work, &["config", "user.email", "test@local"])?;
        std::fs::write(work.join("a.txt"), "base\n")?;
        let _ = git(&work, &["add", "."])?;
        let _ = git(&work, &["commit", "-q", "-m", "base"])?;
        let _ = git(&work, &["push", "-q", "origin", "staging"])?;

        let _ = git(&work, &["checkout", "-q", "-b", "topic"])?;
        std::fs::write(work.join("a.txt"), "topic\n")?;
        let _ = git(&work, &["add", "."])?;
        let _ = git(&work, &["commit", "-q", "-m", "topic"])?;
        let _ = git(&work, &["push", "-q", "origin", "topic"])?;
        let topic_sha = git(&work, &["rev-parse", "HEAD"])?;
        Ok((forge, topic_sha))
    }

    fn assert_sha256_service_repo_and_pr(forge: std::path::PathBuf, repo_name: &str, topic_sha: &str) -> Result<()> {
        assert_eq!(topic_sha.len(), 64);
        let svc = AnvilService::open_memory(forge)?;
        let repos = svc.list_repos()?;
        let repo = repos
            .first()
            .ok_or_else(|| anyhow::anyhow!("expected {repo_name} repo"))?;
        assert_eq!(repo.default_branch, "staging");
        assert_eq!(repo.branches, vec!["staging", "topic"]);

        let pr = svc.create_pr(repo_name, None, "topic", "staging", "test", "", false, "tester")?;
        assert_eq!(pr.head_sha, topic_sha);
        assert_eq!(pr.head_branch, "topic");
        assert_eq!(pr.base_branch, "staging");
        Ok(())
    }

    #[test]
    fn service_handles_sha256_repo_with_utf8_bom_config() -> Result<()> {
        let root = std::env::temp_dir().join(format!("anvil-test-sha256-bom-service-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let (forge, topic_sha) = seed_sha256_forge(&root, "bom", |orig| {
            let mut out = vec![0xEF, 0xBB, 0xBF];
            out.extend_from_slice(&orig);
            out
        })?;
        assert_sha256_service_repo_and_pr(forge, "bom", &topic_sha)?;
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn service_handles_sha256_repo_with_multiline_config() -> Result<()> {
        let root = std::env::temp_dir().join(format!("anvil-test-sha256-multiline-service-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        let (forge, topic_sha) = seed_sha256_forge(&root, "multiline", |orig| {
            String::from_utf8_lossy(&orig)
                .replace("objectformat = sha256", "objectformat = sha\\\n256")
                .into_bytes()
        })?;
        assert_sha256_service_repo_and_pr(forge, "multiline", &topic_sha)?;
        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
