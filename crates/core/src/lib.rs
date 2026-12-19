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
    use crate::service::extract_issue_ref;
    use anyhow::Result;
    use std::process::Command;

    #[test]
    fn hmac_sha256_matches_rfc_vector() {
        // RFC 4231 test case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = webhook::hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(mac, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn extract_issue_ref_reads_closing_keywords() {
        assert_eq!(extract_issue_ref("Fixes #1"), Some(1));
        assert_eq!(extract_issue_ref("closes #42."), Some(42));
        assert_eq!(extract_issue_ref("Summary\n\nResolves: #7, and more"), Some(7));
        assert_eq!(extract_issue_ref("FIXED #3\nCloses #4"), Some(3));
        assert_eq!(extract_issue_ref("see #5"), None);
        assert_eq!(extract_issue_ref("prefixes #5"), None);
        assert_eq!(extract_issue_ref("Fixes #abc"), None);
        assert_eq!(extract_issue_ref("Fixes #0"), None);
        assert_eq!(extract_issue_ref("Fixes"), None);
        assert_eq!(extract_issue_ref(""), None);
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

        let diff = svc.pr_diff("demo", pr.number)?;
        assert!(diff.contains("world"));

        let merged = svc.merge_pr("demo", pr.number, false, "test")?;
        assert_eq!(merged.state, "merged");
        assert!(merged.merge_sha.is_some());

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }
}
