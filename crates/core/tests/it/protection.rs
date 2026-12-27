use super::fixture::{init_work_repo, push_env, push_with, Fixture};
use super::support::{self, git, temp_base};
use anvil_core::AnvilService;
use anyhow::{ensure, Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub(super) fn fixture(tag: &str) -> Result<Fixture> {
    let base = temp_base(tag);
    let (forge, work) = (base.join("forge"), base.join("work"));
    let svc = AnvilService::open_memory(forge.clone())?;
    init_work_repo(&svc, &forge, &work)?;
    commit(&work, "base")?;
    push(&work, &["origin", "staging"])?;
    git(&work, &["checkout", "-q", "-b", "feat/1"])?;
    commit(&work, "one")?;
    push(&work, &["-u", "origin", "feat/1"])?;
    Ok(Fixture { base, forge, work, svc })
}

pub(super) fn commit(work: &Path, content: &str) -> Result<String> {
    support::commit(work, "f.txt", content)
}

pub(super) fn push(work: &Path, args: &[&str]) -> Result<()> {
    push_with(work, args, &[])
}

fn bare_repo(fx: &Fixture, name: &str) -> Result<PathBuf> {
    let bare = fx.forge.join(format!("{name}.git"));
    git(&fx.base, &["init", "-q", "--bare", &bare.to_string_lossy()])?;
    Ok(bare)
}

pub(super) fn assert_rejected(out: &Output, why: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "push should be rejected ({why})");
    assert!(stderr.contains(why), "expected `{why}` in: {stderr}");
}

fn remote_sha(fx: &Fixture, branch: &str) -> Result<String> {
    git(&fx.work, &["ls-remote", "origin", &format!("refs/heads/{branch}")])
        .map(|s| s.split_whitespace().next().unwrap_or_default().to_string())
}

#[test]
fn protected_branch_rejects_force_push_deletion_and_direct_push() -> Result<()> {
    let fx = fixture("push")?;
    let before = remote_sha(&fx, "staging")?;

    git(&fx.work, &["checkout", "-q", "staging"])?;
    commit(&fx.work, "direct")?;
    assert_rejected(&push_env(&fx.work, &["origin", "staging"], &[])?, "direct push");

    git(&fx.work, &["reset", "-q", "--hard", "HEAD~1"])?;
    git(&fx.work, &["commit", "-q", "--amend", "-m", "rewritten"])?;
    let force = ["--force", "origin", "staging"];
    assert_rejected(&push_env(&fx.work, &force, &[])?, "force-push");
    assert_rejected(
        &push_env(&fx.work, &force, &[("ANVIL_INTERNAL_MERGE", "1")])?,
        "force-push",
    );

    assert_rejected(&push_env(&fx.work, &["origin", ":staging"], &[])?, "delete");
    assert_rejected(&push_env(&fx.work, &["origin", "HEAD:main"], &[])?, "create");

    assert_eq!(remote_sha(&fx, "staging")?, before);
    assert_eq!(remote_sha(&fx, "main")?, "");
    Ok(())
}

#[test]
fn feature_branches_push_and_force_push_freely() -> Result<()> {
    let fx = fixture("feature")?;
    commit(&fx.work, "two")?;
    push(&fx.work, &["origin", "feat/1"])?;
    git(&fx.work, &["reset", "-q", "--hard", "HEAD~1"])?;
    git(&fx.work, &["commit", "-q", "--amend", "-m", "rewritten"])?;
    let rewritten = git(&fx.work, &["rev-parse", "HEAD"])?;
    push(&fx.work, &["--force", "origin", "feat/1"])?;
    assert_eq!(remote_sha(&fx, "feat/1")?, rewritten);
    for branch in ["drover/issue-9", "wip/x", "fix/y"] {
        push(&fx.work, &["origin", &format!("HEAD:{branch}")])?;
        push(&fx.work, &["origin", &format!(":{branch}")])?;
    }
    Ok(())
}

#[test]
fn internal_merge_flag_and_owner_token_allow_fast_forward_only() -> Result<()> {
    let fx = fixture("owner")?;
    git(&fx.work, &["checkout", "-q", "staging"])?;
    let first = commit(&fx.work, "merged by anvil")?;
    push_with(&fx.work, &["origin", "staging"], &[("ANVIL_INTERNAL_MERGE", "1")])?;
    assert_eq!(remote_sha(&fx, "staging")?, first);

    commit(&fx.work, "hotfix")?;
    let out = push_env(&fx.work, &["origin", "staging"], &[("ANVIL_OWNER_TOKEN", "guess")])?;
    assert_rejected(&out, "direct push");

    let token = fx.svc.rotate_owner_token("demo", "test")?;
    assert!(fx.svc.get_protection("demo")?.owner_token_set);
    let out = push_env(&fx.work, &["origin", "staging"], &[("ANVIL_OWNER_TOKEN", "wrong")])?;
    assert_rejected(&out, "direct push");
    push_with(&fx.work, &["origin", "staging"], &[("ANVIL_OWNER_TOKEN", &token)])?;

    let promoted = commit(&fx.work, "promote")?;
    let opt = format!("anvil-owner-token={token}");
    push(&fx.work, &["-o", &opt, "origin", "staging"])?;
    assert_eq!(remote_sha(&fx, "staging")?, promoted);
    Ok(())
}

#[test]
fn protection_settings_are_configurable_per_repo() -> Result<()> {
    let fx = fixture("settings")?;
    let defaults = fx.svc.get_protection("demo")?;
    assert_eq!(defaults.protected_branches, ["main", "master", "staging"]);
    assert!(defaults.require_checks.is_empty() && !defaults.reject_co_authored_by && defaults.updated_at.is_none());

    let globs = ["main".to_string(), "release/*".to_string()];
    let updated = fx.svc.set_protection("demo", Some(&globs), None, None, "test")?;
    assert_eq!(updated.protected_branches, globs);
    git(&fx.work, &["checkout", "-q", "staging"])?;
    commit(&fx.work, "now allowed")?;
    push(&fx.work, &["origin", "staging"])?;
    assert_rejected(&push_env(&fx.work, &["origin", "HEAD:release/1"], &[])?, "create");
    let merge_env = [("ANVIL_INTERNAL_MERGE", "1")];
    push_with(&fx.work, &["origin", "HEAD:release/1"], &merge_env)?;
    assert_rejected(&push_env(&fx.work, &["origin", ":release/1"], &[])?, "delete");

    let checks = ["gatekeeper".to_string()];
    let updated = fx.svc.set_protection("demo", None, Some(&checks), None, "test")?;
    assert_eq!(
        (updated.protected_branches, updated.require_checks),
        (globs.to_vec(), checks.to_vec())
    );

    let bad = ["main'; rm -rf /".to_string()];
    assert!(fx.svc.set_protection("demo", Some(&bad), None, None, "test").is_err());
    assert!(fx.svc.set_protection("missing", None, None, None, "test").is_err());
    Ok(())
}

#[test]
fn merge_pr_requires_passing_checks_on_live_head_sha() -> Result<()> {
    let fx = fixture("checks")?;
    fx.svc
        .set_protection("demo", None, Some(&["gatekeeper".to_string()]), None, "test")?;
    let pr = fx.open_pr("feat/1", "staging", "feat")?;

    let err = fx.svc.merge_pr("demo", pr.number, false, "test");
    assert!(err.is_err_and(|e| e.to_string().contains("gatekeeper=missing")));
    fx.svc
        .set_check("demo", &pr.head_sha, "gatekeeper", "fail", "", "test")?;
    let err = fx.svc.merge_pr("demo", pr.number, false, "test");
    assert!(err.is_err_and(|e| e.to_string().contains("gatekeeper=fail")));

    fx.svc
        .set_check("demo", &pr.head_sha, "gatekeeper", "pass", "", "test")?;
    let live = commit(&fx.work, "two")?;
    push(&fx.work, &["origin", "feat/1"])?;
    let err = fx.svc.merge_pr("demo", pr.number, false, "test");
    assert!(err.is_err_and(|e| e.to_string().contains(&live)));
    assert_eq!(fx.svc.get_pr("demo", pr.number)?.state, "open");

    fx.svc.set_check("demo", &live, "gatekeeper", "pass", "", "test")?;
    let merged = fx.svc.merge_pr("demo", pr.number, false, "test")?;
    assert_eq!(merged.state, "merged");
    let staging = remote_sha(&fx, "staging")?;
    assert_eq!(merged.merge_sha.as_deref(), Some(staging.as_str()));
    git(&fx.work, &["fetch", "-q", "origin"])?;
    assert_eq!(git(&fx.work, &["diff", "origin/staging", &live])?, "");
    Ok(())
}

#[test]
fn reconcile_backfills_hooks_and_chains_existing_hooks() -> Result<()> {
    let fx = fixture("backfill")?;
    let (legacy, custom) = (bare_repo(&fx, "legacy")?, bare_repo(&fx, "custom")?);
    let both = bare_repo(&fx, "both")?;
    let foreign =
        "#!/bin/sh\n: 'the hook of a company guard, longer than the line that marks the hooks anvil manages itself'\n\
                   while read -r o n r; do echo \"guard saw $r\" >&2; done\nexit 1\n";
    let foreign_hook = custom.join("hooks/pre-receive");
    std::fs::write(&foreign_hook, foreign)?;
    std::fs::write(both.join("hooks/pre-receive"), "#!/bin/sh\n")?;
    std::fs::write(both.join("hooks/pre-receive.chained"), "#!/bin/sh\n")?;
    Command::new("chmod").arg("+x").arg(&foreign_hook).status()?;

    let reports = fx.svc.reconcile_protection()?;
    let installed = |repo: &str| reports.iter().find(|r| r.repo == repo).map(|r| r.installed);
    assert_eq!(installed("demo"), Some(true));
    assert_eq!(installed("legacy"), Some(true));
    assert_eq!(installed("custom"), Some(true));
    assert_eq!(installed("both"), Some(false));
    let hook = std::fs::read_to_string(legacy.join("hooks/pre-receive"))?;
    assert!(hook.contains("anvil-managed") && hook.contains("main|master|staging"));
    assert_eq!(
        std::fs::read_to_string(custom.join("hooks/pre-receive.chained"))?,
        foreign
    );
    let again = fx.svc.reconcile_protection()?;
    assert!(again.iter().any(|r| r.repo == "custom" && r.installed));

    let out = push_env(&fx.work, &[&custom.to_string_lossy(), "feat/1"], &[])?;
    assert_rejected(&out, "guard saw refs/heads/feat/1");
    Ok(())
}

#[test]
fn bug_107_another_spelling_never_reaches_the_repo_or_its_hook() -> Result<()> {
    let fx = fixture("spelling")?;
    let (branches, checks) = (["release/*".to_string()], ["ci".to_string()]);
    fx.svc
        .set_protection("demo", Some(&branches), Some(&checks), Some(true), "test")?;
    fx.svc.rotate_owner_token("demo", "test")?;
    let hook = fx.base.join("forge/demo.git/hooks/pre-receive");
    let before = std::fs::read(&hook)?;
    let pr = fx
        .svc
        .create_pr("demo", None, "feat/1", "staging", "t", "", false, "test")?;

    for mask in 1..16_u32 {
        let upper = |(i, c): (usize, char)| if mask >> i & 1 == 1 { c.to_ascii_uppercase() } else { c };
        let other = &"demo".chars().enumerate().map(upper).collect::<String>();
        let refused = fx.svc.create_repo(other, "main", "test");
        assert!(refused.is_err_and(|e| e.to_string().contains("`demo.git` already exists")));
        assert!(!fx.svc.repo_exists(other));
        let missing = [
            fx.svc.get_protection(other).map(drop),
            fx.svc.set_protection(other, None, Some(&[]), None, "test").map(drop),
            fx.svc.rotate_owner_token(other, "test").map(drop),
            fx.svc.list_issues(other, true).map(drop),
            fx.svc.list_prs(other, true).map(drop),
            fx.svc
                .create_pr(other, None, "feat/1", "staging", "t", "", false, "test")
                .map(drop),
            fx.svc.merge_pr(other, pr.number, false, "test").map(drop),
            fx.svc.mirror_push(other, "unused", "staging", true, "test").map(drop),
        ];
        for (i, res) in missing.into_iter().enumerate() {
            assert!(
                res.is_err_and(|e| e.is::<anvil_core::git::RepoNotFound>()),
                "{other} call {i}"
            );
        }
        assert_eq!(std::fs::read(&hook)?, before);
    }

    let stored = fx.svc.get_protection("demo")?;
    fx.svc.create_repo("demo", "main", "test")?;
    assert_eq!(std::fs::read(&hook)?, before);
    assert_eq!(fx.svc.get_protection("demo")?, stored);
    assert!(stored.owner_token_set && stored.reject_co_authored_by);
    Ok(())
}

#[test]
fn owner_tokens_are_random_and_rotation_replaces_the_old_one() -> Result<()> {
    let fx = fixture("tokens")?;
    let first = fx.svc.rotate_owner_token("demo", "test")?;
    let second = fx.svc.rotate_owner_token("demo", "test")?;
    for token in [&first, &second] {
        let hex = token.strip_prefix("anvo_").unwrap_or_default();
        assert!(hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()), "{token}");
    }
    assert_ne!(first, second);
    git(&fx.work, &["checkout", "-q", "staging"])?;
    commit(&fx.work, "hotfix")?;
    let out = push_env(&fx.work, &["origin", "staging"], &[("ANVIL_OWNER_TOKEN", &first)])?;
    assert_rejected(&out, "direct push");
    push_with(&fx.work, &["origin", "staging"], &[("ANVIL_OWNER_TOKEN", &second)])?;
    Ok(())
}

#[test]
fn non_utf8_foreign_hook_is_chained_and_unreadable_hook_is_left_alone() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture("foreign")?;
    let binary_hooks = bare_repo(&fx, "binary")?.join("hooks");
    let locked_hooks = bare_repo(&fx, "locked")?.join("hooks");
    let binary: &[u8] = b"#!/bin/sh\n# \xff\xfe not utf-8\nexit 0\n";
    std::fs::write(binary_hooks.join("pre-receive"), binary)?;
    let locked = locked_hooks.join("pre-receive");
    std::fs::write(&locked, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;

    let reports = fx.svc.reconcile_protection()?;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))?;
    let installed = |repo: &str| reports.iter().find(|r| r.repo == repo).map(|r| r.installed);
    assert_eq!(installed("binary"), Some(true));
    assert_eq!(std::fs::read(binary_hooks.join("pre-receive.chained"))?, binary);
    assert!(std::fs::read_to_string(binary_hooks.join("pre-receive"))?.contains("anvil-managed"));
    assert_eq!(installed("locked"), Some(false));
    assert_eq!(std::fs::read_to_string(&locked)?, "#!/bin/sh\nexit 0\n");
    assert!(!locked_hooks.join("pre-receive.chained").exists());
    Ok(())
}

#[test]
fn failed_hook_install_leaves_stored_settings_and_token_unchanged() -> Result<()> {
    let fx = fixture("atomic")?;
    let hooks = fx.forge.join("demo.git/hooks");
    let checks = ["gatekeeper".to_string()];
    fx.svc.set_protection("demo", None, Some(&checks), None, "test")?;
    let token = fx.svc.rotate_owner_token("demo", "test")?;
    let before = fx.svc.get_protection("demo")?;
    let managed = std::fs::read_to_string(hooks.join("pre-receive"))?;

    std::fs::write(hooks.join("pre-receive"), "#!/bin/sh\nexit 0\n")?;
    std::fs::write(hooks.join("pre-receive.chained"), "#!/bin/sh\nexit 0\n")?;
    assert!(fx
        .svc
        .set_protection("demo", Some(&[]), Some(&[]), None, "test")
        .is_err());
    assert!(fx.svc.rotate_owner_token("demo", "test").is_err());
    assert_eq!(fx.svc.get_protection("demo")?, before);

    std::fs::write(hooks.join("pre-receive"), &managed)?;
    std::fs::remove_file(hooks.join("pre-receive.chained"))?;
    git(&fx.work, &["checkout", "-q", "staging"])?;
    commit(&fx.work, "hotfix")?;
    push_with(&fx.work, &["origin", "staging"], &[("ANVIL_OWNER_TOKEN", &token)])?;
    Ok(())
}

#[test]
fn concurrent_changes_from_two_processes_do_not_undo_each_other() -> Result<()> {
    let base = temp_base("protect-race");
    let (forge, db) = (base.join("forge"), base.join("anvil.db"));
    let owner = AnvilService::open(forge.clone(), &db)?;
    let agent = AnvilService::open(forge, &db)?;
    owner.create_repo("demo", "staging", "test")?;
    for round in 0..20 {
        let (branches, checks) = ([format!("release/{round}")], [format!("check-{round}")]);
        std::thread::scope(|scope| {
            let strengthen = scope.spawn(|| owner.set_protection("demo", None, Some(&checks), None, "owner"));
            agent.set_protection("demo", Some(&branches), None, None, "agent")?;
            strengthen
                .join()
                .map_err(|_| anyhow::anyhow!("owner thread panicked"))?
        })?;
        let stored = owner.get_protection("demo")?;
        assert_eq!(
            (stored.protected_branches, stored.require_checks),
            (branches.to_vec(), checks.to_vec())
        );
    }
    Ok(())
}

#[test]
fn reject_co_authored_by_blocks_ai_trailers_on_push() -> Result<()> {
    let fx = fixture("ai-push")?;
    let updated = fx.svc.set_protection("demo", None, None, Some(true), "test")?;
    assert!(updated.reject_co_authored_by);
    let base_sha = remote_sha(&fx, "feat/1")?;

    for (idx, trailer) in [
        "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>",
        "Co-Authored-By: Anthropic Bot <bot@anthropic.com>",
        "co-authored-by: Codex <codex@openai.com>",
        "Co-Authored-By: GitHub Copilot <copilot@github.com>",
        "  Co-Authored-By: Antigravity <agent@local>",
    ]
    .iter()
    .enumerate()
    {
        git(&fx.work, &["reset", "-q", "--hard", &base_sha])?;
        commit(&fx.work, &format!("feat {idx}\n\n{trailer}"))?;
        let out = push_env(&fx.work, &["origin", "feat/1"], &[])?;
        assert_rejected(&out, "AI Co-Authored-By");
        assert_rejected(
            &push_env(&fx.work, &["origin", "HEAD:feat/new"], &[])?,
            "AI Co-Authored-By",
        );
    }

    let token = fx.svc.rotate_owner_token("demo", "test")?;
    git(&fx.work, &["checkout", "-q", "staging"])?;
    commit(&fx.work, "hotfix\n\nCo-Authored-By: Claude <noreply@anthropic.com>")?;
    let out = push_env(&fx.work, &["origin", "staging"], &[("ANVIL_OWNER_TOKEN", &token)])?;
    assert_rejected(&out, "AI Co-Authored-By");

    git(&fx.work, &["checkout", "-q", "feat/1"])?;
    git(&fx.work, &["reset", "-q", "--hard", &base_sha])?;
    let clean = commit(
        &fx.work,
        "mention Claude and Copilot in body\n\nCo-Authored-By: Jane Doe <jane@example.com>",
    )?;
    push(&fx.work, &["origin", "feat/1"])?;
    assert_eq!(remote_sha(&fx, "feat/1")?, clean);
    Ok(())
}

#[test]
fn reject_co_authored_by_blocks_merge_pr_with_ai_trailers() -> Result<()> {
    let fx = fixture("ai-merge")?;
    commit(&fx.work, "wip\n\nCo-Authored-By: Copilot <copilot@github.com>")?;
    push(&fx.work, &["origin", "feat/1"])?;
    let pr = fx.open_pr("feat/1", "staging", "Feature")?;
    fx.svc.set_protection("demo", None, None, Some(true), "test")?;

    let err = fx.svc.merge_pr("demo", pr.number, false, "test");
    assert!(err.is_err_and(|e| e.to_string().contains("AI Co-Authored-By")));
    assert_eq!(fx.svc.get_pr("demo", pr.number)?.state, "open");

    fx.svc.set_protection("demo", None, None, Some(false), "test")?;
    let merged = fx.svc.merge_pr("demo", pr.number, false, "test")?;
    assert_eq!(merged.state, "merged");
    git(&fx.work, &["fetch", "-q", "origin"])?;
    let body = git(&fx.work, &["log", "-1", "--format=%B", "origin/staging"])?;
    assert!(
        !body.contains("Copilot"),
        "squash merge should strip Copilot trailer: {body}"
    );
    Ok(())
}

#[test]
fn unknown_repo_has_no_protection() {
    let base = std::env::temp_dir().join(format!("anvil-protect-unknown-{}", std::process::id()));
    let svc = AnvilService::open_memory(base.join("forge"));
    assert!(svc.is_ok_and(|s| !s.repo_exists("missing") && s.get_protection("missing").is_err()));
}

const ZERO: &str = "0000000000000000000000000000000000000000";

fn seeded_main(tag: &str) -> Result<(Fixture, PathBuf, String)> {
    let fx = fixture(tag)?;
    let env = [("ANVIL_INTERNAL_MERGE", "1")];
    push_with(&fx.work, &["origin", "staging:main"], &env)?;
    let (bare, main) = (fx.forge.join("demo.git"), remote_sha(&fx, "main")?);
    Ok((fx, bare, main))
}

fn raw_receive_pack(bare: &Path, old: &str, new: &str, refname: &str) -> Result<String> {
    let line = format!("{old} {new} {refname}\0report-status delete-refs");
    let mut request = format!("{:04x}{line}0000", line.len() + 4).into_bytes();
    if new != ZERO {
        let pack = Command::new("git")
            .current_dir(bare)
            .args(["pack-objects", "--stdout", "-q"])
            .stdin(Stdio::null())
            .output()?;
        ensure!(pack.status.success(), "{}", String::from_utf8_lossy(&pack.stderr));
        request.extend(pack.stdout);
    }
    let mut child = Command::new("git")
        .env_remove("ANVIL_INTERNAL_MERGE")
        .env_remove("ANVIL_OWNER_TOKEN")
        .args(["receive-pack", "--stateless-rpc"])
        .arg(bare)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().context("receive-pack stdin")?.write_all(&request)?;
    Ok(String::from_utf8_lossy(&child.wait_with_output()?.stdout).into_owned())
}

#[test]
fn bug_106_case_variants_of_protected_branches_are_refused_loose_and_packed() -> Result<()> {
    let (fx, bare, main) = seeded_main("case")?;
    let staging = remote_sha(&fx, "staging")?;
    let token = fx.svc.rotate_owner_token("demo", "test")?;
    for packed in [false, true] {
        if packed {
            git(&bare, &["pack-refs", "--all"])?;
        }
        for target in [
            "refs/heads/MAIN",
            "refs/heads/Main",
            "refs/heads/STAGING",
            "refs/heads/\u{17f}taging",
            "refs/heads/\u{fb06}aging",
            "refs/heads/ma\u{200c}in",
            "refs/heads/\u{feff}staging",
            "refs/HEADS/main",
            "refs/head\u{17f}/main",
            "refs/he\u{200c}ads/main",
        ] {
            let refspec = format!("HEAD:{target}");
            for env in [&[][..], &[("ANVIL_OWNER_TOKEN", token.as_str())]] {
                let out = push_env(&fx.work, &["origin", &refspec], env)?;
                assert_rejected(&out, "differs only by case");
            }
            assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"])?, main, "{target}");
            assert_eq!(git(&bare, &["rev-parse", "refs/heads/staging"])?, staging, "{target}");
        }
    }
    let out = push_env(&fx.work, &["origin", "HEAD:refs/heads/Master"], &[])?;
    assert_rejected(&out, "create protected branch");
    Ok(())
}

#[test]
fn bug_106_raw_updates_and_deletes_of_case_variants_are_refused_loose_and_packed() -> Result<()> {
    let (fx, bare, main) = seeded_main("raw")?;
    let feat = remote_sha(&fx, "feat/1")?;
    for packed in [false, true] {
        if packed {
            git(&bare, &["pack-refs", "--all"])?;
        }
        for refname in ["refs/heads/main", "refs/heads/MAIN", "refs/HEADS/main"] {
            for new in [feat.as_str(), ZERO] {
                let report = raw_receive_pack(&bare, &main, new, refname)?;
                assert!(
                    report.contains(&format!("ng {refname} pre-receive hook declined")),
                    "{refname} {new}: {report}"
                );
                assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"])?, main);
            }
        }
    }
    let report = raw_receive_pack(&bare, ZERO, &feat, "refs/heads/feat/raw")?;
    assert!(report.contains("ok refs/heads/feat/raw"), "{report}");
    Ok(())
}

fn tree(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() && !path.ends_with("objects") {
            found.extend(tree(&path)?);
        }
        found.push(path);
    }
    found.sort();
    Ok(found)
}

#[test]
fn malformed_ref_names_are_refused_before_they_touch_the_disk() -> Result<()> {
    let (fx, bare, main) = seeded_main("malformed")?;
    let feat = remote_sha(&fx, "feat/1")?;
    for round in ["ascii", "non-ascii"] {
        let before = tree(&fx.base)?;
        for refname in [
            "refs/heads/../../../pwned/\u{e9}",
            "refs/heads/../../pwned",
            "refs/heads/../promotion.json",
            "refs/heads/../hooks/pre-receive.chained",
            "refs/heads/a/../../../\u{e9}",
            "refs/heads/..",
            "refs/heads/./\u{e9}",
            "refs/heads//\u{e9}",
            "refs/heads/\u{e9}.lock",
            "refs/../\u{e9}",
            "../\u{e9}",
            "--branch",
        ] {
            for new in [feat.as_str(), ZERO] {
                let report = raw_receive_pack(&bare, ZERO, new, refname)?;
                assert!(
                    report.contains(&format!("ng {refname} pre-receive hook declined")),
                    "{refname} {new}: {report}"
                );
                assert_eq!(tree(&fx.base)?, before, "{refname} {new}");
            }
        }
        commit(&fx.work, round)?;
        push(&fx.work, &["origin", "HEAD:feat/1", "HEAD:refs/heads/feat/\u{e9}"])?;
        let env = [("ANVIL_INTERNAL_MERGE", "1")];
        push_with(&fx.work, &["origin", "HEAD:refs/heads/main"], &env)?;
        assert_ne!(remote_sha(&fx, "main")?, main);
    }
    Ok(())
}

#[test]
fn one_push_compares_each_branch_with_the_others_in_it() -> Result<()> {
    let (fx, bare, _) = seeded_main("case-batch")?;
    let distinct = ["a", "\u{e9}/1", "\u{e9}/2", "\u{f1}", "b"].map(|name| format!("HEAD:refs/heads/fix/{name}"));
    let mut args = vec!["origin"];
    args.extend(distinct.iter().map(String::as_str));
    push(&fx.work, &args)?;
    commit(&fx.work, "two")?;
    push(&fx.work, &args)?;

    std::fs::create_dir_all(fx.base.join("probe/a;b"))?;
    let aliased = fx.base.join("probe/a\u{37e}b").exists();
    for (first, second) in [("a;b", "a\u{37e}b"), ("c\u{37e}d", "c;d")] {
        let both = [first, second].map(|name| format!("HEAD:refs/heads/new/{name}"));
        let out = push_env(&fx.work, &["origin", &both[0], &both[1]], &[])?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), !aliased, "{first} {second}: {stderr}");
        assert_eq!(stderr.contains("differs only by case from branch"), aliased, "{stderr}");
    }
    assert!(!tree(&bare)?
        .iter()
        .any(|path| path.to_string_lossy().contains("anvil-case-probe")));
    Ok(())
}

#[test]
fn unprotected_branches_cannot_overwrite_each_other_by_case() -> Result<()> {
    let (fx, bare, _) = seeded_main("case-feature")?;
    push(&fx.work, &["origin", "HEAD:refs/heads/feat/ABC-1"])?;
    let first = commit(&fx.work, "two")?;
    push(&fx.work, &["origin", "HEAD:refs/heads/feat/ABC-1"])?;
    git(&bare, &["pack-refs", "--all"])?;

    commit(&fx.work, "three")?;
    let out = push_env(&fx.work, &["origin", "HEAD:refs/heads/feat/abc-1"], &[])?;
    assert_rejected(&out, "differs only by case from branch 'feat/ABC-1'");
    assert_eq!(remote_sha(&fx, "feat/ABC-1")?, first);
    let both = ["origin", "HEAD:refs/heads/fix/New", "HEAD:refs/heads/fix/new"];
    assert_rejected(&push_env(&fx.work, &both, &[])?, "differs only by case");
    assert_eq!(remote_sha(&fx, "fix/new")?, "");

    push(&fx.work, &["origin", ":refs/heads/feat/ABC-1"])?;
    push(&fx.work, &["origin", "HEAD:refs/heads/feat/abc-1"])?;
    Ok(())
}

#[test]
fn non_ascii_branches_cannot_alias_an_existing_file_name() -> Result<()> {
    let (fx, bare, _) = seeded_main("case-unicode")?;
    push(&fx.work, &["origin", "HEAD:refs/heads/feat/\u{e01}\u{e32}\u{e19}"])?;
    for (existing, pushed) in [
        ("feat/\u{c9}t\u{e9}", "feat/\u{e9}t\u{e9}"),
        ("feat/a;b", "feat/a\u{37e}b"),
        ("feat/c\u{37e}d", "feat/c;d"),
        ("feat/e;f", "feat/e\u{37e}f/g"),
        ("feat/\u{d1}/1", "feat/\u{f1}"),
    ] {
        let existing_ref = format!("refs/heads/{existing}");
        push(&fx.work, &["origin", &format!("HEAD:{existing_ref}")])?;
        git(&bare, &["pack-refs", "--all"])?;
        let before = git(&bare, &["rev-parse", &existing_ref])?;

        let (first, second) = (fx.base.join("probe-1"), fx.base.join("probe-2"));
        std::fs::create_dir_all(first.join(existing))?;
        std::fs::create_dir_all(second.join(pushed))?;
        let aliased = first.join(pushed).exists() || second.join(existing).exists();
        commit(&fx.work, pushed)?;
        let out = push_env(&fx.work, &["origin", &format!("HEAD:refs/heads/{pushed}")], &[])?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), !aliased, "{pushed}: {stderr}");
        assert_eq!(git(&bare, &["rev-parse", &existing_ref])?, before, "{pushed}");
        push(&fx.work, &["origin", &format!("HEAD:{existing_ref}")])?;
    }
    let nested = [
        "origin",
        ":refs/heads/feat/\u{e01}\u{e32}\u{e19}",
        "HEAD:refs/heads/feat/\u{e01}\u{e32}\u{e19}/1",
    ];
    push(&fx.work, &nested)?;
    for entry in std::fs::read_dir(&bare)? {
        assert!(!entry?.file_name().to_string_lossy().starts_with("anvil-case-probe"));
    }
    Ok(())
}

#[test]
fn protected_patterns_match_in_any_case() -> Result<()> {
    let fx = fixture("case-pattern")?;
    fx.svc
        .set_protection("demo", Some(&["Work/*".to_string()]), None, None, "test")?;
    for branch in ["Work/1", "work/1", "WORK/1", "wor\u{212a}/1", "wo\u{200d}rk/1"] {
        let out = push_env(&fx.work, &["origin", &format!("HEAD:refs/heads/{branch}")], &[])?;
        assert_rejected(&out, "create protected branch");
    }
    Ok(())
}
