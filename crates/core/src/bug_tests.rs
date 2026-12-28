use crate::git::{check_leaks, git_command, mirror_push, validate_branch_name};
use crate::model::{ForgeEvent, PullRequest};
use crate::service::extract_issue_refs;
use crate::test_support::{commit, git, init_work, temp_base, TempBase};
use crate::webhook::validate_webhook_url;
use crate::AnvilService;
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::PathBuf;

struct Demo {
    base: TempBase,
    svc: AnvilService,
}

impl Demo {
    fn new(tag: &str) -> Result<Self> {
        let base = temp_base(tag);
        let svc = AnvilService::open_memory(base.join("forge"))?;
        svc.create_repo("demo", "staging", "test")?;
        let demo = Self { base, svc };
        init_work(&demo.work(), "staging", &demo.bare().to_string_lossy())?;
        Ok(demo)
    }

    fn work(&self) -> PathBuf {
        self.base.join("work")
    }

    fn bare(&self) -> PathBuf {
        self.base.join("forge/demo.git")
    }

    fn push(&self, branch: &str, file: &str, content: &str) -> Result<String> {
        let sha = commit(&self.work(), file, content)?;
        git(
            &self.work(),
            &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
        )?;
        Ok(sha)
    }

    fn set_head(&self, branch: &str, sha: &str) -> Result<()> {
        let path = self.bare().join("refs/heads").join(branch);
        Ok(std::fs::write(path, format!("{sha}\n"))?)
    }

    fn open_pr(&self, branch: &str) -> Result<PullRequest> {
        self.svc
            .create_pr("demo", None, branch, "staging", "t", "", false, "test")
    }

    fn set_state(&self, number: u64, state: &str) -> Result<PullRequest> {
        self.svc
            .update_pr("demo", number, None, None, None, Some(state), "test")
    }

    fn synced_heads(&self, number: u64) -> Result<Vec<String>> {
        let mut events = self.svc.recent_events(Some("demo"), 20)?;
        events.retain(|e| e.kind == "pr.synchronize" && e.data.get("number").and_then(Value::as_u64) == Some(number));
        let sha = |e: &ForgeEvent| Some(e.data.get("sha")?.as_str()?.to_string());
        Ok(events.iter().rev().filter_map(sha).collect())
    }
}

fn sequences<T: Copy>(ops: &[T], len: usize) -> Vec<Vec<T>> {
    (0..len).fold(vec![Vec::new()], |all, _| {
        all.iter()
            .flat_map(|seq| ops.iter().map(|op| [seq.as_slice(), &[*op]].concat()))
            .collect()
    })
}

fn with_inserted(text: &str, extra: &str) -> Vec<String> {
    (0..=text.len())
        .filter_map(|at| text.split_at_checked(at))
        .map(|(head, tail)| format!("{head}{extra}{tail}"))
        .collect()
}

#[test]
fn bug_1_every_closing_reference_links_its_issue_and_nothing_else_does() {
    let refs = |body: &str| extract_issue_refs(body, "demo");
    let none = Vec::<u64>::new();
    for stem in [
        ["close", "closes", "closed"],
        ["fix", "fixes", "fixed"],
        ["resolve", "resolves", "resolved"],
    ]
    .concat()
    {
        let title = format!("{}{}", stem[..1].to_uppercase(), &stem[1..]);
        for word in [stem.to_string(), stem.to_uppercase(), title] {
            for (open, close) in [("", ""), ("", ":"), ("**", "**"), ("_", "_"), ("(", ""), ("- ", "")] {
                for (number, end) in [(1, ""), (42, "."), (u64::MAX, ", and more"), (7, ")"), (8, "**")] {
                    let body = |target: &str| format!("Intro\n\n{open}{word}{close} {target}#{number}{end}\n");
                    for ours in ["", "demo", "owner/demo", "`", "["] {
                        assert_eq!(refs(&body(ours)), [number], "{:?}", body(ours));
                    }
                    for foreign in ["other", "owner/other", "demo/other", "demos", "PR"] {
                        assert_eq!(refs(&body(foreign)), none, "{:?}", body(foreign));
                    }
                    let quoted = format!("> {open}{word}{close} #{number}{end}");
                    assert_eq!(refs(&quoted), none, "{quoted:?}");
                }
            }
            for other in [
                format!("pre{word}"),
                format!("{word}r"),
                format!("un-{word}"),
                "see".into(),
            ] {
                assert_eq!(refs(&format!("{other} #5")), none, "{other}");
            }
        }
    }
}

#[test]
fn bug_35_leak_rules_fire_at_the_token_length_and_never_below_it() -> Result<()> {
    const ALNUM: &str = "a1B2c3D4e5F6g7H8i9J0k1L2";
    const UPPER: &str = "A1B2C3D4E5F6G7H8J9K0L1M2";
    let rules = [
        ("github-classic-token", ["gh", "p_"].concat(), ALNUM, 20),
        ("github-pat", ["github_", "pat_"].concat(), ALNUM, 20),
        ("anthropic-key", ["sk-", "ant-"].concat(), ALNUM, 20),
        ("openai-project-key", ["sk-", "proj-"].concat(), ALNUM, 20),
        ("slack-token", ["xox", "b-"].concat(), ALNUM, 20),
        ("aws-access-key", ["AK", "IA"].concat(), UPPER, 16),
    ];
    let pem = |label: &str| ["-----BEGIN ", label, "PRIV", "ATE KEY-----\n"].concat();
    let mut near = format!("{}-----BEGIN PUBLIC KEY-----\n", pem("RSA ").to_lowercase());
    let demo = Demo::new("bug-35")?;
    for (label, prefix, body, min) in &rules {
        for len in 0..*min {
            near.push_str(&format!("{prefix}{}\n", &body[..len]));
            near.push_str(&format!("{prefix}{}!{}\n", &body[..len], &body[len..]));
        }
        for len in [*min, min + 1, body.len()] {
            std::fs::write(
                demo.work().join(format!("{label}.{len}")),
                format!("x={prefix}{}\n", &body[..len]),
            )?;
        }
    }
    for (i, label) in ["", "RSA ", "OPENSSH "].into_iter().enumerate() {
        std::fs::write(demo.work().join(format!("private-key.{i}")), pem(label))?;
    }
    demo.push("leaks", "readme", "leaks")?;
    git(&demo.work(), &["rm", "-qr", "."])?;
    demo.push("near", "near.txt", &near)?;

    let forge = demo.base.join("forge");
    let mut want: Vec<String> = Vec::new();
    for (label, sizes) in rules
        .iter()
        .map(|(label, _, body, min)| (*label, [*min, min + 1, body.len()]))
        .chain([("private-key", [0, 1, 2])])
    {
        want.extend(sizes.map(|size| format!("{label} in refs/heads/leaks:{label}.{size}")));
    }
    assert_eq!(check_leaks(&forge, "demo", "leaks")?, want);
    assert_eq!(check_leaks(&forge, "demo", "near")?, Vec::<String>::new());
    Ok(())
}

#[test]
fn bug_63_branch_names_are_accepted_exactly_when_git_reads_them_as_one_plain_branch() -> Result<()> {
    let parts = [
        "a", "-", ".", "/", "@", "{", "~", "^", ":", " ", "\n", "*", "\\", ".lock",
    ];
    let mut accepted = Vec::new();
    for name in (1..=4).flat_map(|len| sequences(&parts, len)).map(|seq| seq.concat()) {
        let part_ok = |part: &str| !part.is_empty() && !part.starts_with('.') && part.strip_suffix(".lock").is_none();
        let plain = !name.starts_with('-')
            && !name.ends_with('.')
            && !name.contains(|c: char| c.is_control() || "~^:?*[\\ ".contains(c))
            && !name.contains("..")
            && !name.contains("@{")
            && name.split('/').all(part_ok);
        assert_eq!(validate_branch_name(&name).is_ok(), plain, "{name:?}");
        if plain && name.len() < 4 {
            accepted.push(name);
        }
    }
    assert!(accepted.len() > 50, "{accepted:?}");
    for name in accepted.iter().step_by(accepted.len().div_ceil(32)) {
        let git_ok = git_command()
            .args(["check-ref-format", &format!("refs/heads/{name}")])
            .status()?;
        assert!(git_ok.success(), "{name:?}");
    }
    Ok(())
}

#[test]
fn bug_63_no_remote_can_carry_an_option_a_transport_helper_or_a_hidden_character() -> Result<()> {
    let demo = Demo::new("bug-63")?;
    let forge = demo.base.join("forge");
    let good = [
        "https://u@example.com/r.git",
        "ssh://git@example.com:22/r",
        "git@example.com:r",
        "/srv/r.git",
    ];
    let mut bad: Vec<String> = Vec::new();
    for url in good {
        for hidden in [" ", "\n", "\0", "\t", "\u{7f}", "\u{a0}"] {
            bad.extend(with_inserted(url, hidden));
        }
        for helper in ["ext", "EXT", "fd", "https", "a+b", "a-b.c", ""] {
            bad.push(format!("{helper}::{url}"));
        }
        for option in ["-", "--receive-pack=touch ", "--exec=", "-o"] {
            bad.push(format!("{option}{url}"));
        }
    }
    for scheme in ["ext", "git", "ftp", "HTTPS", "rsync", "-ssh", ""] {
        bad.push(format!("{scheme}://example.com/r.git"));
    }
    for host in ["-oProxyCommand=x", "git@-oProxyCommand=x", "-u@example.com", "", "git@"] {
        bad.extend(["https", "http", "ssh"].map(|scheme| format!("{scheme}://{host}/r.git")));
        bad.push(format!("{host}:r.git"));
    }
    for url in bad {
        let refused = mirror_push(&forge, "demo", &url, "staging", false);
        assert!(
            refused.is_err_and(|e| e.to_string().contains("invalid remote url")),
            "{url:?}"
        );
    }
    Ok(())
}

#[test]
fn bug_66_no_url_smuggles_a_protocol_an_option_or_a_line_break_into_curl() {
    let good = [
        "http://example.com",
        "https://user:pass@example.com:8080/hook?x=1#y",
        "HTTPS://[::1]/a",
    ];
    let hidden = (0..=0x20).chain([0x7f, 0x85, 0xa0, 0x2028]).filter_map(char::from_u32);
    for bad in hidden.map(String::from) {
        for url in good.iter().flat_map(|url| with_inserted(url, &bad)) {
            assert!(validate_webhook_url(&url).is_err(), "{url:?}");
        }
    }
    let curl =
        "dict file ftp ftps gopher gophers imap imaps ldap ldaps mqtt pop3 pop3s rtsp smb smbs smtp smtps telnet \
                tftp -http --config=http httpx xhttp";
    for scheme in curl.split_whitespace().chain([""]) {
        assert!(
            validate_webhook_url(&format!("{scheme}://example.com/")).is_err(),
            "{scheme}"
        );
    }
    for url in good {
        assert!(validate_webhook_url(url).is_ok(), "{url}");
        for option in ["-o", "--", "-K"] {
            assert!(
                validate_webhook_url(&format!("{option}{url}")).is_err(),
                "{option}{url}"
            );
        }
    }
    for tail in ["", "/", "/hook", "?q", "#f", ":80", ":80/x", "u@", "u:p@/x", "\\x"] {
        assert!(validate_webhook_url(&format!("http://{tail}")).is_err(), "{tail}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HeadOp {
    Push,
    Rewind,
    Get,
    List,
    Sync,
    Close,
    Reopen,
}

fn replay(demo: &Demo, branch: &str, shas: &[String], ops: &[HeadOp]) -> Result<()> {
    use HeadOp::{Close, Get, List, Push, Reopen, Rewind, Sync};
    let mut later = shas.iter();
    let start = later.next().context("first commit")?;
    let (mut live, mut stored, mut open, mut events) = (start, start, true, Vec::new());
    demo.set_head(branch, live)?;
    let number = demo.open_pr(branch)?.number;
    for op in ops.iter().chain(&[Get]) {
        let reads = open && matches!(op, Get | List | Sync) || !open && *op == Reopen;
        if reads && stored != live {
            stored = live;
            events.push(live.as_str());
        }
        match op {
            Push => live = later.next().context("next commit")?,
            Rewind => live = start,
            Close => open = false,
            Reopen => open = true,
            Get | List | Sync => {}
        }
        let head = match op {
            Push | Rewind => demo.set_head(branch, live).map(|()| None)?,
            Sync => demo.svc.sync_pr_heads("demo", "git-push").map(|_| None)?,
            Get => Some(demo.svc.get_pr("demo", number)?.head_sha),
            Close => Some(demo.set_state(number, "closed")?.head_sha),
            Reopen => Some(demo.set_state(number, "open")?.head_sha),
            List => {
                let listed = demo.svc.list_prs("demo", true)?;
                let ours = listed.into_iter().find(|pr| pr.number == number);
                assert_eq!(ours.is_some(), open, "{ops:?}");
                ours.map(|pr| pr.head_sha)
            }
        };
        assert!(head.is_none_or(|sha| sha == *stored), "{op:?} in {ops:?}");
    }
    assert_eq!(demo.synced_heads(number)?, events, "{ops:?}");
    if open {
        demo.set_state(number, "closed")?;
    }
    Ok(())
}

#[test]
fn bug_2_an_open_pr_follows_its_branch_through_every_short_history() -> Result<()> {
    use HeadOp::{Close, Get, List, Push, Reopen, Rewind, Sync};
    let demo = Demo::new("bug-2")?;
    let shas = ["one", "two", "three", "four"]
        .iter()
        .map(|text| demo.push("seed", "a.txt", text))
        .collect::<Result<Vec<_>>>()?;
    let histories = sequences(&[Push, Rewind, Get, List, Sync, Close, Reopen], 3);
    for (i, ops) in histories.iter().enumerate() {
        replay(&demo, &format!("run-{i}"), &shas, ops)?;
    }
    Ok(())
}

#[test]
fn bug_89_no_short_history_leaves_two_open_prs_for_the_same_branches() -> Result<()> {
    let demo = Demo::new("bug-89")?;
    let sha = demo.push("seed", "a.txt", "one")?;
    let ops = [
        None,
        Some((0, "closed")),
        Some((0, "open")),
        Some((1, "closed")),
        Some((1, "open")),
    ];
    for (i, run) in sequences(&ops, 4).iter().enumerate() {
        let branch = format!("run-{i}");
        demo.set_head(&branch, &sha)?;
        let mut prs: Vec<(u64, bool)> = Vec::new();
        for op in run {
            let taken = |except: Option<usize>| prs.iter().enumerate().any(|(i, pr)| pr.1 && Some(i) != except);
            let Some((at, state)) = *op else {
                let made = demo.open_pr(&branch);
                assert_eq!(made.is_ok(), !taken(None), "{run:?}");
                prs.extend(made.ok().map(|pr| (pr.number, true)));
                continue;
            };
            let Some((number, _)) = prs.get(at).copied() else {
                continue;
            };
            let allowed = state == "closed" || !taken(Some(at));
            assert_eq!(demo.set_state(number, state).is_ok(), allowed, "{run:?}");
            if allowed {
                prs.get_mut(at).context("known PR")?.1 = state == "open";
            }
        }
        let listed: Vec<u64> = demo.svc.list_prs("demo", true)?.iter().map(|pr| pr.number).collect();
        let open: Vec<u64> = prs.iter().filter(|pr| pr.1).map(|pr| pr.0).collect();
        assert!(open.len() < 2 && listed == open, "{run:?}: {listed:?} {open:?}");
        for number in open {
            demo.set_state(number, "closed")?;
        }
    }
    Ok(())
}
