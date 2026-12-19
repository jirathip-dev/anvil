#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "CLI binary prints user-facing output to stdout/stderr"
)]

use anvil_core::{default_db_path, default_forge_dir, AnvilService};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "anvil",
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
}

#[derive(Subcommand)]
enum ReposCmd {
    Ls,
    Create {
        name: String,
        #[arg(long, default_value = "main")]
        default_branch: String,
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

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let forge_dir = cli.forge_dir.unwrap_or_else(default_forge_dir);
    let db_path = cli.db.unwrap_or_else(default_db_path);
    let svc = Arc::new(AnvilService::open(forge_dir, &db_path)?);

    match cli.cmd {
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
                        println!(
                            "PR #{} [{}] {} -> {} {}",
                            p.number, p.state, p.head_branch, p.base_branch, p.title
                        );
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
            } => {
                let repo = repo
                    .or(repo_flag)
                    .ok_or_else(|| anyhow::anyhow!("a repository is required"))?;
                let p = svc.create_pr(&repo, issue, &head, &base, &title, &body, "cli")?;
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    type CreateArgs = (Option<String>, Option<String>, Option<u64>, String);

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
                        ..
                    },
            } => Ok((repo, repo_flag, issue, body)),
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
        let (repo, flag, issue, body) = parse_create(&base)?;
        assert_eq!(repo.as_deref(), Some("anvil"));
        assert_eq!((flag, issue, body.as_str()), (None, None, ""));
        Ok(())
    }

    #[test]
    fn pr_alias_with_repo_flag_issue_and_body() -> Result<()> {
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
        ];
        let (repo, flag, issue, body) = parse_create(&args)?;
        assert_eq!(
            (repo, flag.as_deref(), issue, body.as_str()),
            (None, Some("anvil"), Some(1), "Fixes #1")
        );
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
