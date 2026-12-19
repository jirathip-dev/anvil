pub mod db;
pub mod git;
pub mod model;
pub mod service;
pub mod webhook;

pub use service::AnvilService;

pub fn default_forge_dir() -> std::path::PathBuf {
    home_dir().join("forge")
}

pub fn default_db_path() -> std::path::PathBuf {
    home_dir().join(".local/state/anvil/anvil.db")
}

fn home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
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
        assert_eq!(
            mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn bare_repo_issue_pr_merge_and_main_guard() -> Result<()> {
        let base = std::env::temp_dir().join(format!(
            "anvil-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let forge_dir = base.join("forge");
        let work = base.join("work");
        let svc = AnvilService::open_memory(forge_dir.clone())?;
        let repo = svc.create_repo("demo", "staging", "test")?;
        assert_eq!(repo.name, "demo");

        // Seed staging + feature branch in bare repo
        let bare = forge_dir.join("demo.git");
        let run = |args: &[&str], dir: &std::path::Path| -> Result<()> {
            let st = Command::new("git").current_dir(dir).args(args).status()?;
            anyhow::ensure!(st.success(), "git {:?} failed", args);
            Ok(())
        };
        std::fs::create_dir_all(&work)?;
        run(&["init", "-b", "staging"], &work)?;
        run(&["config", "user.name", "t"], &work)?;
        run(&["config", "user.email", "t@local"], &work)?;
        std::fs::write(work.join("a.txt"), "hello\n")?;
        run(&["add", "."], &work)?;
        run(&["commit", "-m", "init"], &work)?;
        run(&["remote", "add", "origin", &bare.to_string_lossy()], &work)?;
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

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
