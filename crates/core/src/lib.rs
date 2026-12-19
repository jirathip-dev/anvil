pub mod db;
pub mod git;
pub mod model;
pub mod service;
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
    use anyhow::Result;
    use std::process::Command;

    #[test]
    fn hmac_sha256_matches_rfc_vector() {
        // RFC 4231 test case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = webhook::hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(mac, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn bare_repo_issue_pr_merge_and_main_guard() -> Result<()> {
        let base = std::env::temp_dir().join(format!(
            "anvil-test-{}",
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

        let issue = svc.create_issue("demo", "Add b.txt", "body", &["feat".into()], "test")?;
        assert_eq!(issue.number, 1);
        let pr = svc.create_pr("demo", Some(1), "feat/1", "staging", "Add b.txt", "", "test")?;
        assert_eq!(pr.number, 2);
        let diff = svc.pr_diff("demo", pr.number)?;
        assert!(diff.contains("world"));

        let merged = svc.merge_pr("demo", pr.number, false, "test")?;
        assert_eq!(merged.state, "merged");
        assert!(merged.merge_sha.is_some());

        drop(std::fs::remove_dir_all(&base));
        Ok(())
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
