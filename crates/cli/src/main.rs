#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI binary prints user-facing output to stdout/stderr"
)]

use anvil_core::model::PullRequest;
use anvil_core::{default_db_path, default_forge_dir, AnvilService};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

mod timer;
mod update;

#[derive(Parser)]
#[command(
    name = "anvil",
    version = env!("ANVIL_VERSION"),
    about = "Headless local git forge with Git Smart HTTP, REST/SSE, webhooks, and MCP"
)]
struct Cli {
    #[arg(long, global = true)]
    forge_dir: Option<PathBuf>,

    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Repos {
        #[command(subcommand)]
        sub: ReposCmd,
    },
    Issues {
        #[command(subcommand)]
        sub: IssuesCmd,
    },
    #[command(visible_alias = "pr")]
    Prs {
        #[command(subcommand)]
        sub: PrsCmd,
    },
    Mirror {
        repo: String,
        remote_url: String,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        no_leak_check: bool,
    },
    Webhook {
        #[command(subcommand)]
        sub: WebhookCmd,
    },
    Key {
        #[command(subcommand)]
        sub: KeyCmd,
    },
    /// Import issues, comments, and PRs from a Drover v1 SQLite state.db
    ImportDrover {
        v1_db: PathBuf,
    },
    Serve {
        #[arg(long, default_value = "127.0.0.1:7781")]
        bind: String,
        #[arg(
            long,
            help = "Serve the web UI (SPA build output) from this directory [env: ANVIL_UI_DIR]"
        )]
        ui_dir: Option<PathBuf>,
    },
    Mcp,
    /// Install the newest GitHub Release build (checked against SHA256SUMS) and restart `dev.anvil.serve`
    SelfUpdate(SelfUpdateArgs),
    /// Manage the `dev.anvil.serve` launchd/systemd job
    Timer {
        #[command(subcommand)]
        sub: TimerCmd,
    },
}

#[derive(clap::Args)]
struct SelfUpdateArgs {
    /// GitHub repository the `anvil` releases are published on
    #[arg(long, default_value = "jirathip-dev/anvil")]
    repo: String,
    /// Follow `build-<sha7>` releases of main, or `build-staging-<sha7>` prereleases of staging
    #[arg(long, value_enum, default_value = "main")]
    channel: update::Channel,
    /// Install this release tag of `anvil` instead of the channel's newest (`--ui-dir` still syncs the newest UI)
    #[arg(long)]
    tag: Option<String>,
    /// Install even when the running build is the release's
    #[arg(long)]
    force: bool,
    /// Print what would be installed without downloading
    #[arg(long)]
    dry_run: bool,
    /// Do not restart `dev.anvil.serve` after swapping the binary
    #[arg(long)]
    no_restart: bool,
    /// Binary to replace (default: this one); a swap still restarts this host's `dev.anvil.serve` unless
    /// `--no-restart` is given
    #[arg(long)]
    bin: Option<PathBuf>,
    /// Also sync the `anvil-ui` dist tarball into this directory
    #[arg(long)]
    ui_dir: Option<PathBuf>,
    /// GitHub repository the `anvil-ui` releases are published on
    #[arg(long, default_value = "jirathip-dev/anvil-ui")]
    ui_repo: String,
}

#[derive(Subcommand)]
enum TimerCmd {
    /// Write and load `dev.anvil.serve` running this binary's `serve` (idempotent)
    Install {
        #[arg(long, default_value = timer::DEFAULT_BIND)]
        bind: String,
        /// Replace a job file that has other contents
        #[arg(long)]
        force: bool,
    },
    /// Show whether `dev.anvil.serve` is written, current and loaded
    Status {
        #[arg(long, default_value = timer::DEFAULT_BIND)]
        bind: String,
    },
}

#[derive(Subcommand)]
enum ReposCmd {
    Ls,
    Create {
        name: String,
        #[arg(long, default_value = "main")]
        default_branch: String,
    },
    /// Show or change branch protection and required checks, and (re)install the `pre-receive` hook
    Protect {
        /// Repository name; omit with `--all`
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        repo: Option<String>,
        /// Protected branch name or glob; repeat to set the full list (replaces the current one)
        #[arg(long = "branch", value_name = "PATTERN", conflicts_with = "no_protected_branches")]
        branches: Vec<String>,
        /// Clear the protected branch list (no branch is protected)
        #[arg(long)]
        no_protected_branches: bool,
        /// Check that must be `pass` on a PR's head before merge; repeat to set the full list
        #[arg(long = "require-check", value_name = "NAME", conflicts_with = "no_required_checks")]
        require_checks: Vec<String>,
        /// Clear the required checks
        #[arg(long)]
        no_required_checks: bool,
        /// Reject pushes and PR merges whose commits carry AI `Co-Authored-By:` trailers
        #[arg(long, conflicts_with = "no_reject_co_authored_by")]
        reject_co_authored_by: bool,
        /// Allow AI `Co-Authored-By:` trailers on pushes (squash merges still strip them)
        #[arg(long)]
        no_reject_co_authored_by: bool,
        /// Mint a new owner promotion/hotfix token for direct pushes and print it once
        #[arg(long)]
        rotate_owner_token: bool,
        /// Install or refresh the hook on every bare repo in the forge dir (backfill)
        #[arg(long, conflicts_with_all = [
            "branches", "no_protected_branches", "require_checks", "no_required_checks",
            "reject_co_authored_by", "no_reject_co_authored_by", "rotate_owner_token"
        ])]
        all: bool,
    },
}

#[derive(Subcommand)]
enum IssuesCmd {
    Ls {
        repo: String,
        #[arg(long)]
        all: bool,
    },
    Get {
        repo: String,
        number: u64,
    },
    New {
        repo: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long = "label")]
        labels: Vec<String>,
    },
    Close {
        repo: String,
        number: u64,
    },
    Comment {
        repo: String,
        number: u64,
        body: String,
    },
}

#[derive(Subcommand)]
enum PrsCmd {
    Ls {
        repo: String,
        #[arg(long)]
        all: bool,
    },
    /// Open a pull request from `--head` into `--base`
    Create {
        /// Repository name (or pass `--repo`)
        #[arg(required_unless_present = "repo_flag", conflicts_with = "repo_flag")]
        repo: Option<String>,
        #[arg(long = "repo", value_name = "REPO")]
        repo_flag: Option<String>,
        #[arg(long)]
        head: String,
        #[arg(long)]
        base: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        /// Linked issue; defaults to a `Fixes #N` / `Closes #N` reference in the body
        #[arg(long)]
        issue: Option<u64>,
        /// Open the pull request as a draft
        #[arg(long)]
        draft: bool,
    },
    /// Edit a pull request's title, body, and/or draft status
    Edit {
        repo: String,
        number: u64,
        #[arg(long, required_unless_present_any = ["body", "body_file", "draft", "ready"])]
        title: Option<String>,
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the new body from a file (`-` for stdin)
        #[arg(long, value_name = "PATH")]
        body_file: Option<PathBuf>,
        /// Mark the pull request as a draft
        #[arg(long, conflicts_with = "ready")]
        draft: bool,
        /// Mark the pull request as ready for review
        #[arg(long, conflicts_with = "draft")]
        ready: bool,
    },
    Diff {
        repo: String,
        number: u64,
    },
    Merge {
        repo: String,
        number: u64,
        #[arg(long)]
        allow_main: bool,
    },
}

#[derive(Subcommand)]
enum WebhookCmd {
    Ls,
    Add {
        url: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long = "event")]
        events: Vec<String>,
        #[arg(long, default_value = "")]
        secret: String,
    },
    Rm {
        id: i64,
    },
}

#[derive(Subcommand)]
enum KeyCmd {
    Create { name: String },
    Ls,
    Revoke { name: String },
}

fn print_json<T: serde::Serialize>(val: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(val)?);
    Ok(())
}

/// The contents of `path`, or of stdin when `path` is `-`.
fn read_body_file(path: &std::path::Path) -> Result<String> {
    if path.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
        return Ok(buf);
    }
    std::fs::read_to_string(path).with_context(|| format!("reading --body-file {}", path.display()))
}

fn pr_lock_timeout_from_env() -> Result<Option<std::time::Duration>> {
    match std::env::var("ANVIL_PR_LOCK_TIMEOUT_MS") {
        Ok(raw) if !raw.trim().is_empty() => {
            let ms: u64 = raw
                .trim()
                .parse()
                .with_context(|| format!("invalid ANVIL_PR_LOCK_TIMEOUT_MS `{raw}`"))?;
            Ok(Some(std::time::Duration::from_millis(ms)))
        }
        _ => Ok(None),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cmd = match cli.cmd {
        Cmd::SelfUpdate(args) => return self_update(args),
        Cmd::Timer { sub } => return timer_cmd(&sub, cli.forge_dir, cli.db, cli.json),
        cmd => cmd,
    };
    let forge_dir = cli.forge_dir.unwrap_or_else(default_forge_dir);
    let db_path = cli.db.unwrap_or_else(default_db_path);
    let mut svc = AnvilService::open(forge_dir, &db_path)?;
    if let Some(timeout) = pr_lock_timeout_from_env()? {
        svc = svc.with_pr_lock_timeout(timeout);
    }
    let svc = Arc::new(svc);

    match cmd {
        Cmd::Repos { sub } => match sub {
            ReposCmd::Ls => {
                let repos = svc.list_repos()?;
                if cli.json {
                    print_json(&repos)?;
                } else {
                    for r in repos {
                        println!(
                            "{:<28} default={:<8} open_issues={:<4} open_prs={}",
                            r.name, r.default_branch, r.open_issues, r.open_prs
                        );
                    }
                }
            }
            ReposCmd::Create { name, default_branch } => {
                let r = svc.create_repo(&name, &default_branch, "cli")?;
                print_json(&r)?;
            }
            ReposCmd::Protect {
                repo,
                branches,
                no_protected_branches,
                require_checks,
                no_required_checks,
                reject_co_authored_by,
                no_reject_co_authored_by,
                rotate_owner_token,
                all,
            } => {
                if all {
                    return backfill_protection(&svc);
                }
                let repo = repo.ok_or_else(|| anyhow::anyhow!("a repository is required"))?;
                let checks = (no_required_checks || !require_checks.is_empty()).then_some(require_checks);
                let branches = (no_protected_branches || !branches.is_empty()).then_some(branches);
                let reject_co_authored = if reject_co_authored_by {
                    Some(true)
                } else if no_reject_co_authored_by {
                    Some(false)
                } else {
                    None
                };
                let p = svc.set_protection(&repo, branches.as_deref(), checks.as_deref(), reject_co_authored, "cli")?;
                if rotate_owner_token {
                    let token = svc.rotate_owner_token(&repo, "cli")?;
                    eprintln!(
                        "owner token for {repo} (shown once): push with `git push -o anvil-owner-token=<token> ...` \
                         or {}=<token>",
                        anvil_core::protect::OWNER_TOKEN_ENV
                    );
                    println!("{token}");
                } else {
                    print_json(&p)?;
                }
            }
        },
        Cmd::Issues { sub } => match sub {
            IssuesCmd::Ls { repo, all } => {
                let items = svc.list_issues(&repo, !all)?;
                if cli.json {
                    print_json(&items)?;
                } else {
                    for i in items {
                        println!("#{} [{}] {}", i.number, i.state, i.title);
                    }
                }
            }
            IssuesCmd::Get { repo, number } => {
                let issue = svc.get_issue(&repo, number)?;
                let comments = svc.list_comments(&repo, number)?;
                print_json(&serde_json::json!({ "issue": issue, "comments": comments }))?;
            }
            IssuesCmd::New {
                repo,
                title,
                body,
                labels,
            } => {
                let i = svc.create_issue(&repo, &title, &body, &labels, "cli")?;
                print_json(&i)?;
            }
            IssuesCmd::Close { repo, number } => {
                let i = svc.update_issue(&repo, number, None, None, Some("closed"), None, "cli")?;
                print_json(&i)?;
            }
            IssuesCmd::Comment { repo, number, body } => {
                let c = svc.add_comment(&repo, number, "cli", &body)?;
                print_json(&c)?;
            }
        },
        Cmd::Prs { sub } => match sub {
            PrsCmd::Ls { repo, all } => {
                let items = svc.list_prs(&repo, !all)?;
                if cli.json {
                    print_json(&items)?;
                } else {
                    for p in items {
                        println!("{}", format_pr_line(&p));
                    }
                }
            }
            PrsCmd::Create {
                repo,
                repo_flag,
                head,
                base,
                title,
                body,
                issue,
                draft,
            } => {
                let repo = repo
                    .or(repo_flag)
                    .ok_or_else(|| anyhow::anyhow!("a repository is required"))?;
                let p = svc.create_pr(&repo, issue, &head, &base, &title, &body, draft, "cli")?;
                print_json(&p)?;
            }
            PrsCmd::Edit {
                repo,
                number,
                title,
                body,
                body_file,
                draft,
                ready,
            } => {
                let body = match body_file {
                    Some(path) => Some(read_body_file(&path)?),
                    None => body,
                };
                let draft = resolve_edit_draft(draft, ready);
                let p = svc.update_pr(&repo, number, title.as_deref(), body.as_deref(), draft, "cli")?;
                print_json(&p)?;
            }
            PrsCmd::Diff { repo, number } => {
                println!("{}", svc.pr_diff(&repo, number)?);
            }
            PrsCmd::Merge {
                repo,
                number,
                allow_main,
            } => {
                let p = svc.merge_pr(&repo, number, allow_main, "cli")?;
                print_json(&p)?;
            }
        },
        Cmd::Mirror {
            repo,
            remote_url,
            branch,
            no_leak_check,
        } => {
            let sha = svc.mirror_push(&repo, &remote_url, &branch, !no_leak_check, "cli")?;
            println!("mirrored {repo}:{branch} -> {remote_url} ({sha})");
        }
        Cmd::Webhook { sub } => match sub {
            WebhookCmd::Ls => print_json(&svc.list_webhooks()?)?,
            WebhookCmd::Add {
                url,
                repo,
                events,
                secret,
            } => {
                let w = svc.add_webhook(&url, repo.as_deref(), &events, &secret)?;
                print_json(&w)?;
            }
            WebhookCmd::Rm { id } => println!("removed={}", svc.remove_webhook(id)?),
        },
        Cmd::Key { sub } => match sub {
            KeyCmd::Create { name } => println!("{}", svc.create_agent_key(&name)?),
            KeyCmd::Ls => print_json(&svc.list_agent_keys()?)?,
            KeyCmd::Revoke { name } => println!("revoked={}", svc.revoke_agent_key(&name)?),
        },
        Cmd::ImportDrover { v1_db } => {
            let summary = svc.import_from_drover_v1(&v1_db)?;
            print_json(&summary)?;
        }
        Cmd::Serve { bind, ui_dir } => {
            for report in svc.reconcile_protection()? {
                if let Some(err) = report.error {
                    eprintln!("anvil: protection hook not installed on {}: {err}", report.repo);
                }
            }
            let ui_dir = ui_dir.or_else(|| {
                std::env::var_os("ANVIL_UI_DIR")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            });
            anvil_server::serve(svc, &bind, ui_dir).await?;
        }
        Cmd::Mcp => {
            anvil_server::mcp::serve_stdio(&svc)?;
        }
        Cmd::SelfUpdate(_) | Cmd::Timer { .. } => {}
    }
    Ok(())
}

fn self_update(args: SelfUpdateArgs) -> Result<()> {
    let explicit_bin = args.bin.is_some();
    let exe = match args.bin {
        Some(bin) => bin,
        None => std::env::current_exe()?,
    };
    let exe = exe.canonicalize().unwrap_or(exe);
    // `--bin` names another binary: compare the tag with what that binary says it is, not with this build.
    let current = if explicit_bin {
        update::build_sha_of(&exe)
    } else {
        Some(env!("ANVIL_BUILD_SHA7"))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let plan = update::Plan {
        repo: args.repo,
        channel: args.channel,
        tag: args.tag,
        exe,
        asset: format!("anvil-{}", env!("ANVIL_TARGET")),
        current,
        force: args.force,
        dry_run: args.dry_run,
        no_restart: args.no_restart,
        ui_dir: args.ui_dir,
        ui_repo: args.ui_repo,
    };
    let mut restart = || {
        let serve = timer::ServeArgs {
            bind: timer::DEFAULT_BIND.to_owned(),
            ..timer::ServeArgs::default()
        };
        timer::restart_if_loaded(&timer::host_service(&serve)?)
    };
    let mut out = update::Outcome::default();
    let done = update::run_pass(&update::Gh, &plan, &mut restart, &mut out);
    for line in &out.lines {
        println!("{line}");
    }
    done
}

fn timer_cmd(sub: &TimerCmd, forge_dir: Option<PathBuf>, db: Option<PathBuf>, json: bool) -> Result<()> {
    let (TimerCmd::Install { bind, .. } | TimerCmd::Status { bind }) = sub;
    let args = timer::ServeArgs::absolute(bind.clone(), forge_dir, db)?;
    let service = timer::host_service(&args)?;
    match sub {
        TimerCmd::Install { force, .. } => println!("{}", timer::install(&service, *force)?),
        TimerCmd::Status { .. } => {
            let status = service.status()?;
            if json {
                print_json(&timer::status_json(&service, &status))?;
            } else {
                for line in timer::status_lines(&service, &status, &args) {
                    println!("{line}");
                }
            }
        }
    }
    Ok(())
}

/// Install or refresh the protection hook on every bare repo; fails if any repo could not be protected.
fn backfill_protection(svc: &AnvilService) -> Result<()> {
    let reports = svc.reconcile_protection()?;
    print_json(&reports)?;
    let failed = reports.iter().filter(|r| !r.installed).count();
    anyhow::ensure!(failed == 0, "{failed} repo(s) left unprotected");
    Ok(())
}

/// Format one line of `anvil pr ls` text output, marking draft PRs.
fn format_pr_line(p: &PullRequest) -> String {
    let draft = if p.draft { " draft" } else { "" };
    format!(
        "PR #{} [{}{}] {} -> {} {}",
        p.number, p.state, draft, p.head_branch, p.base_branch, p.title
    )
}

/// Translate mutually exclusive `--draft` / `--ready` CLI flags into an optional `draft` update.
fn resolve_edit_draft(draft: bool, ready: bool) -> Option<bool> {
    draft.then_some(true).or_else(|| ready.then_some(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    type CreateArgs = (Option<String>, Option<String>, Option<u64>, String, bool);

    fn parse_create(args: &[&str]) -> Result<CreateArgs> {
        let cli = Cli::try_parse_from(args)?;
        match cli.cmd {
            Cmd::Prs {
                sub:
                    PrsCmd::Create {
                        repo,
                        repo_flag,
                        issue,
                        body,
                        draft,
                        ..
                    },
            } => Ok((repo, repo_flag, issue, body, draft)),
            _ => anyhow::bail!("expected prs create"),
        }
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn prs_create_parses_positional_repo() -> Result<()> {
        let base = [
            "anvil", "prs", "create", "anvil", "--head", "feat", "--base", "staging", "--title", "T",
        ];
        let (repo, flag, issue, body, draft) = parse_create(&base)?;
        assert_eq!(repo.as_deref(), Some("anvil"));
        assert_eq!((flag, issue, body.as_str(), draft), (None, None, "", false));
        Ok(())
    }

    #[test]
    fn pr_alias_with_repo_flag_issue_body_and_draft() -> Result<()> {
        let args = [
            "anvil",
            "pr",
            "create",
            "--repo",
            "anvil",
            "--head",
            "drover/issue-1",
            "--base",
            "staging",
            "--title",
            "T",
            "--body",
            "Fixes #1",
            "--issue",
            "1",
            "--draft",
        ];
        let (repo, flag, issue, body, draft) = parse_create(&args)?;
        assert_eq!(
            (repo, flag.as_deref(), issue, body.as_str(), draft),
            (None, Some("anvil"), Some(1), "Fixes #1", true)
        );
        Ok(())
    }

    type EditArgs = (Option<String>, Option<String>, Option<PathBuf>, bool, bool);

    fn parse_edit(args: &[&str]) -> Result<EditArgs> {
        match Cli::try_parse_from(args)?.cmd {
            Cmd::Prs {
                sub:
                    PrsCmd::Edit {
                        title,
                        body,
                        body_file,
                        draft,
                        ready,
                        ..
                    },
            } => Ok((title, body, body_file, draft, ready)),
            _ => anyhow::bail!("expected prs edit"),
        }
    }

    #[test]
    fn prs_edit_needs_a_field_and_one_body_source() -> Result<()> {
        let base = ["anvil", "pr", "edit", "anvil", "7"];
        let with = |extra: &[&'static str]| [&base[..], extra].concat();
        assert_eq!(
            parse_edit(&with(&["--body", "B"]))?,
            (None, Some("B".into()), None, false, false)
        );
        assert_eq!(
            parse_edit(&with(&["--title", "T"]))?,
            (Some("T".into()), None, None, false, false)
        );
        assert_eq!(
            parse_edit(&with(&["--title", "T", "--body-file", "-"]))?,
            (Some("T".into()), None, Some(PathBuf::from("-")), false, false)
        );
        assert_eq!(parse_edit(&with(&["--draft"]))?, (None, None, None, true, false));
        assert_eq!(parse_edit(&with(&["--ready"]))?, (None, None, None, false, true));
        assert_eq!(
            parse_edit(&with(&["--title", "T", "--draft"]))?,
            (Some("T".into()), None, None, true, false)
        );
        assert_eq!(
            parse_edit(&with(&["--body", "B", "--ready"]))?,
            (None, Some("B".into()), None, false, true)
        );
        assert!(parse_edit(&base).is_err(), "an edit with nothing to change is refused");
        assert!(parse_edit(&with(&["--body", "B", "--body-file", "f"])).is_err());
        assert!(parse_edit(&with(&["--draft", "--ready"])).is_err());
        Ok(())
    }

    #[test]
    fn pr_list_line_marks_draft_and_edit_draft_flags_resolve() {
        let mut pr = PullRequest {
            repo: "anvil".into(),
            number: 7,
            issue: None,
            head_branch: "feat/draft".into(),
            base_branch: "staging".into(),
            title: "WIP".into(),
            body: String::new(),
            head_sha: "abc123".into(),
            state: "open".into(),
            draft: false,
            labels: Vec::new(),
            merge_sha: None,
            created_at: 0,
            updated_at: 0,
            merged_at: None,
        };
        assert_eq!(format_pr_line(&pr), "PR #7 [open] feat/draft -> staging WIP");
        pr.draft = true;
        assert_eq!(format_pr_line(&pr), "PR #7 [open draft] feat/draft -> staging WIP");

        assert_eq!(resolve_edit_draft(false, false), None);
        assert_eq!(resolve_edit_draft(true, false), Some(true));
        assert_eq!(resolve_edit_draft(false, true), Some(false));
    }

    #[test]
    fn read_body_file_reads_the_file() -> Result<()> {
        let path = std::env::temp_dir().join(format!("anvil-cli-body-{}", std::process::id()));
        std::fs::write(&path, "## For humans\n")?;
        assert_eq!(read_body_file(&path)?, "## For humans\n");
        std::fs::remove_file(&path)?;
        assert!(read_body_file(&path).is_err_and(|e| e.to_string().contains("--body-file")));
        Ok(())
    }

    #[test]
    fn repos_protect_parses_settings_and_backfill() -> Result<()> {
        let cli = Cli::try_parse_from([
            "anvil",
            "repos",
            "protect",
            "anvil",
            "--branch",
            "main",
            "--branch",
            "release/*",
            "--require-check",
            "gatekeeper",
        ])?;
        let Cmd::Repos {
            sub:
                ReposCmd::Protect {
                    repo,
                    branches,
                    require_checks,
                    all,
                    ..
                },
        } = cli.cmd
        else {
            anyhow::bail!("expected repos protect");
        };
        assert_eq!((repo.as_deref(), all), (Some("anvil"), false));
        assert_eq!(
            (branches, require_checks),
            (vec!["main".into(), "release/*".into()], vec!["gatekeeper".into()])
        );
        assert!(Cli::try_parse_from(["anvil", "repos", "protect", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["anvil", "repos", "protect"]).is_err());
        assert!(Cli::try_parse_from(["anvil", "repos", "protect", "--all", "--branch", "x"]).is_err());
        let clear = Cli::try_parse_from(["anvil", "repos", "protect", "anvil", "--no-protected-branches"])?;
        assert!(matches!(
            clear.cmd,
            Cmd::Repos {
                sub: ReposCmd::Protect {
                    no_protected_branches: true,
                    ..
                }
            }
        ));
        let both = [
            "anvil",
            "repos",
            "protect",
            "anvil",
            "--no-protected-branches",
            "--branch",
            "x",
        ];
        assert!(Cli::try_parse_from(both).is_err());

        let reject = Cli::try_parse_from(["anvil", "repos", "protect", "anvil", "--reject-co-authored-by"])?;
        assert!(matches!(
            reject.cmd,
            Cmd::Repos {
                sub: ReposCmd::Protect {
                    reject_co_authored_by: true,
                    no_reject_co_authored_by: false,
                    ..
                }
            }
        ));
        let allow = Cli::try_parse_from(["anvil", "repos", "protect", "anvil", "--no-reject-co-authored-by"])?;
        assert!(matches!(
            allow.cmd,
            Cmd::Repos {
                sub: ReposCmd::Protect {
                    reject_co_authored_by: false,
                    no_reject_co_authored_by: true,
                    ..
                }
            }
        ));
        assert!(Cli::try_parse_from([
            "anvil",
            "repos",
            "protect",
            "anvil",
            "--reject-co-authored-by",
            "--no-reject-co-authored-by",
        ])
        .is_err());
        assert!(Cli::try_parse_from(["anvil", "repos", "protect", "--all", "--reject-co-authored-by"]).is_err());
        Ok(())
    }

    #[test]
    fn self_update_and_timer_parse() -> Result<()> {
        let cli = Cli::try_parse_from(["anvil", "self-update", "--channel", "staging", "--ui-dir", "/srv/ui"])?;
        let Cmd::SelfUpdate(a) = cli.cmd else {
            anyhow::bail!("expected self-update");
        };
        assert_eq!(
            (a.channel, a.repo.as_str()),
            (update::Channel::Staging, "jirathip-dev/anvil")
        );
        assert_eq!(a.ui_dir, Some(PathBuf::from("/srv/ui")));
        assert!(!a.force && !a.dry_run && !a.no_restart);
        let cli = Cli::try_parse_from(["anvil", "--db", "/x.db", "timer", "install", "--force"])?;
        let Cmd::Timer {
            sub: TimerCmd::Install { bind, force },
        } = cli.cmd
        else {
            anyhow::bail!("expected timer install");
        };
        assert_eq!(
            (bind.as_str(), force, cli.db),
            (timer::DEFAULT_BIND, true, Some(PathBuf::from("/x.db")))
        );
        assert!(Cli::try_parse_from(["anvil", "timer", "status"]).is_ok());
        assert!(Cli::try_parse_from(["anvil", "self-update", "--channel", "dev"]).is_err());
        Ok(())
    }

    #[test]
    fn prs_create_requires_repo_and_head() {
        let no_repo = ["anvil", "prs", "create", "--head", "h", "--base", "b", "--title", "T"];
        assert!(Cli::try_parse_from(no_repo).is_err());
        let both = [
            "anvil", "prs", "create", "a", "--repo", "b", "--head", "h", "--base", "b", "--title", "T",
        ];
        assert!(Cli::try_parse_from(both).is_err());
        let no_head = ["anvil", "prs", "create", "a", "--base", "b", "--title", "T"];
        assert!(Cli::try_parse_from(no_head).is_err());
    }
}
