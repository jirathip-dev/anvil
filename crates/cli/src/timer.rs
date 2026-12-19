//! `anvil timer install` / `status`: the `dev.anvil.serve` launchd (macOS) or systemd (Linux) job, via
//! `farrier-service`.

use anyhow::{bail, Context, Result};
use farrier_service::{Env, Files, Job, Launchd, Log, ProcessType, Restart, Schedule, Service, Status};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(crate) const SERVE: &str = "dev.anvil.serve";
pub(crate) const DEFAULT_BIND: &str = "127.0.0.1:7781";

/// What `anvil serve` runs with: the global `--forge-dir` / `--db` given to `timer install` carry over to the job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ServeArgs {
    pub bind: String,
    pub forge_dir: Option<PathBuf>,
    pub db: Option<PathBuf>,
}

impl ServeArgs {
    /// `forge_dir` and `db` made absolute against this process's cwd: the job runs from `/`, where a relative path
    /// would name another directory.
    pub(crate) fn absolute(bind: String, forge_dir: Option<PathBuf>, db: Option<PathBuf>) -> Result<Self> {
        let abs = |p: Option<PathBuf>| {
            p.map(|p| std::path::absolute(&p).with_context(|| format!("resolving {}", p.display())))
                .transpose()
        };
        Ok(Self {
            bind,
            forge_dir: abs(forge_dir)?,
            db: abs(db)?,
        })
    }

    /// The `anvil … timer install` that writes the job from these args; `force` overwrites a job that differs.
    fn install_command(&self, force: bool) -> String {
        let mut cmd = "anvil".to_owned();
        for (flag, path) in [("--forge-dir", &self.forge_dir), ("--db", &self.db)] {
            if let Some(p) = path {
                cmd.push_str(&format!(" {flag} {}", shell_word(&p.display().to_string())));
            }
        }
        cmd.push_str(" timer install");
        if force {
            cmd.push_str(" --force");
        }
        cmd.push_str(&format!(" --bind {}", shell_word(&self.bind)));
        cmd
    }
}

/// `word` as one POSIX shell word: unchanged when it has only safe characters, else single-quoted.
fn shell_word(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-:@%+=,".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// The `dev.anvil.serve` job running `exe serve` on `args`, logging to `~/.local/state/anvil/serve.log`.
pub(crate) fn serve_job(exe: &Path, args: &ServeArgs, home: &Path) -> Result<Job> {
    for path in [&args.forge_dir, &args.db].into_iter().flatten() {
        if !path.is_absolute() {
            bail!(
                "{} is relative; the job runs from `/`, so give an absolute path",
                path.display()
            );
        }
    }
    let mut words: Vec<OsString> = vec![exe.into(), "serve".into(), "--bind".into(), args.bind.clone().into()];
    if let Some(dir) = &args.forge_dir {
        words.extend(["--forge-dir".into(), dir.into()]);
    }
    if let Some(db) = &args.db {
        words.extend(["--db".into(), db.into()]);
    }
    let h = home.display();
    let path = format!("{h}/.local/bin:{h}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin");
    let job = Job::new(SERVE, words, Schedule::KeepAlive(Restart::Always))?
        .path(&path)
        .log(Log::File(home.join(".local/state/anvil/serve.log")))
        .launchd(Launchd {
            process_type: ProcessType::Interactive,
            abandon_process_group: false,
        });
    Ok(job)
}

/// The serve job of this host, for this binary.
pub(crate) fn host_service(args: &ServeArgs) -> Result<Service> {
    let env = Env::host().context("this host's job manager")?;
    let exe = std::env::current_exe().context("this binary's path")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    Ok(Service::new(serve_job(&exe, args, &env.home)?, &env))
}

/// Writes and loads the job; a job file with other contents is replaced only with `force`.
pub(crate) fn install(service: &Service, force: bool) -> Result<String> {
    if !force && service.status()?.files == Files::Differs {
        bail!(
            "{} has other contents; `anvil timer install --force` replaces it",
            service.label()
        );
    }
    let done = service.install()?;
    Ok(format!("{}: {done}", service.label()))
}

/// Restarts the job when it is loaded; a job that is not installed or not loaded is left alone.
pub(crate) fn restart_if_loaded(service: &Service) -> Result<String> {
    let label = service.label();
    let status = service.status()?;
    if status.files == Files::Missing || !status.loaded {
        return Ok(format!("{label}: not loaded; not restarted"));
    }
    service.restart()?;
    let after = service.status()?;
    match (after.pid, after.refused) {
        (_, Some(why)) => bail!("{label}: restart refused: {why}"),
        (Some(pid), None) => Ok(format!("{label}: restarted (pid {pid})")),
        (None, None) => Ok(format!("{label}: restarted")),
    }
}

pub(crate) fn files_word(files: Files) -> &'static str {
    match files {
        Files::Same => "same",
        Files::Differs => "differs",
        Files::Missing => "missing",
    }
}

/// `status` as JSON, with the job's files and the commands a person runs to fix it.
pub(crate) fn status_json(service: &Service, status: &Status) -> serde_json::Value {
    let files: Vec<String> = service.files().iter().map(|(p, _)| p.display().to_string()).collect();
    let cmds = service.commands();
    serde_json::json!({
        "label": service.label().as_str(),
        "files": files,
        "state": files_word(status.files),
        "loaded": status.loaded,
        "pid": status.pid,
        "refused": status.refused,
        "load": cmds.load,
        "restart": cmds.restart,
        "log": cmds.log,
    })
}

/// `status` as lines for a person. `args` are the flags `service` was built from: the job is compared against them, so
/// a job installed with other flags shows as differing, and the fix names those flags rather than silently defaults.
pub(crate) fn status_lines(service: &Service, status: &Status, args: &ServeArgs) -> Vec<String> {
    let label = service.label();
    let mut lines: Vec<String> = service
        .files()
        .iter()
        .map(|(p, _)| format!("{label}: {} ({})", p.display(), files_word(status.files)))
        .collect();
    let pid = status.pid.map_or_else(|| "-".to_owned(), |p| p.to_string());
    lines.push(format!("{label}: loaded={} pid={pid}", status.loaded));
    if let Some(why) = &status.refused {
        lines.push(format!("{label}: refused: {why}"));
    }
    match (status.files, status.loaded) {
        (Files::Same, true) => {}
        (Files::Differs, _) => {
            lines.push(format!(
                "{label}: differs from a job built with these flags; pass the flags it was installed with"
            ));
            lines.push(format!("fix: {}", args.install_command(true)));
        }
        _ => lines.push(format!("fix: {}", args.install_command(false))),
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use farrier_service::{Installed, Platform, Runner};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Calls = Arc<Mutex<Vec<String>>>;

    fn temp(name: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("anvil-timer-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// A launchd host over `home` whose `launchctl` reports the job loaded (pid 42) once bootstrapped.
    fn env(home: &Path, calls: &Calls) -> Env {
        let seen = Arc::clone(calls);
        let loaded = Arc::new(Mutex::new(false));
        let run = move |tool: &str, args: &[String], _: Duration| {
            let line = format!("{tool} {}", args.join(" "));
            let mut on = loaded.lock().map_err(|_| std::io::Error::other("poisoned"))?;
            if line.contains("bootstrap") {
                *on = true;
            }
            if let Ok(mut c) = seen.lock() {
                c.push(line.clone());
            }
            if line.contains(" print ") {
                return Ok(if *on {
                    (true, "state = running\n\tpid = 42\n".to_owned())
                } else {
                    (false, "Could not find service".to_owned())
                });
            }
            Ok((true, String::new()))
        };
        Env {
            platform: Platform::Launchd,
            home: home.to_path_buf(),
            config_home: home.join(".config"),
            uid: 501,
            tools: "/usr/bin:/bin".into(),
            backoff: Duration::ZERO,
            runner: Some(Runner(Arc::new(run))),
            limit: Duration::from_secs(5),
        }
    }

    fn args() -> ServeArgs {
        ServeArgs {
            bind: DEFAULT_BIND.to_owned(),
            ..ServeArgs::default()
        }
    }

    #[test]
    fn serve_plist_runs_serve_on_bind_with_keepalive_and_log() -> Result<()> {
        let home = PathBuf::from("/home/u");
        let mut a = args();
        a.forge_dir = Some(PathBuf::from("/srv/forge"));
        let job = serve_job(Path::new("/opt/anvil/bin/anvil"), &a, &home)?;
        let files = Service::new(job, &env(&home, &Calls::default())).files();
        let (path, text) = files.first().context("one plist")?;
        assert_eq!(path, &home.join("Library/LaunchAgents/dev.anvil.serve.plist"));
        for want in [
            "<string>dev.anvil.serve</string>",
            "<string>/opt/anvil/bin/anvil</string>",
            "<string>serve</string>",
            "<string>--bind</string>",
            "<string>127.0.0.1:7781</string>",
            "<string>--forge-dir</string>",
            "<string>/srv/forge</string>",
            "<key>KeepAlive</key>",
            "<string>/home/u/.local/state/anvil/serve.log</string>",
            "<string>/home/u/.local/bin:/home/u/.cargo/bin:",
        ] {
            assert!(text.contains(want), "{want} missing from:\n{text}");
        }
        assert!(!text.contains("--db"));
        Ok(())
    }

    #[test]
    fn relative_binary_is_refused() {
        assert!(serve_job(Path::new("anvil"), &args(), Path::new("/home/u")).is_err());
    }

    #[test]
    fn relative_forge_dir_and_db_are_made_absolute_or_refused() -> Result<()> {
        let home = Path::new("/home/u");
        let mut a = args();
        a.db = Some(PathBuf::from("state/anvil.db"));
        let err = serve_job(Path::new("/bin/anvil"), &a, home).err().context("refused")?;
        assert!(err.to_string().contains("state/anvil.db is relative"), "{err}");
        let cwd = std::env::current_dir()?;
        let abs = ServeArgs::absolute(
            DEFAULT_BIND.to_owned(),
            Some(PathBuf::from("forge")),
            Some(PathBuf::from("/x.db")),
        )?;
        assert_eq!(abs.forge_dir, Some(cwd.join("forge")));
        assert_eq!(abs.db, Some(PathBuf::from("/x.db")));
        assert!(serve_job(Path::new("/bin/anvil"), &abs, home).is_ok());
        let fix = format!(
            "anvil --forge-dir {} --db /x.db timer install --force --bind 127.0.0.1:7781",
            cwd.join("forge").display()
        );
        assert_eq!(abs.install_command(true), fix);
        Ok(())
    }

    #[test]
    fn the_fix_command_quotes_paths_for_the_shell() {
        let a = ServeArgs {
            bind: DEFAULT_BIND.to_owned(),
            forge_dir: Some(PathBuf::from("/Users/me/My Forge")),
            db: Some(PathBuf::from("/tmp/it's.db")),
        };
        assert_eq!(
            a.install_command(true),
            r"anvil --forge-dir '/Users/me/My Forge' --db '/tmp/it'\''s.db' timer install --force --bind 127.0.0.1:7781"
        );
    }

    #[test]
    fn install_is_idempotent_and_status_reads_back() -> Result<()> {
        let home = temp("install")?;
        let calls = Calls::default();
        let svc = Service::new(serve_job(Path::new("/bin/anvil"), &args(), &home)?, &env(&home, &calls));
        assert_eq!(svc.status()?.files, Files::Missing);
        assert_eq!(install(&svc, false)?, "dev.anvil.serve: written");
        let st = svc.status()?;
        assert_eq!((st.files, st.loaded, st.pid), (Files::Same, true, Some(42)));
        assert!(status_lines(&svc, &st, &args()).iter().all(|l| !l.starts_with("fix:")));
        assert_eq!(svc.install()?, Installed::Unchanged);
        let json = status_json(&svc, &st);
        assert_eq!(json.get("state"), Some(&serde_json::json!("same")));
        assert_eq!(json.get("pid"), Some(&serde_json::json!(42)));
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn a_missing_job_fix_keeps_the_flags_it_was_checked_with() -> Result<()> {
        let home = temp("missingflags")?;
        let a = ServeArgs {
            bind: "0.0.0.0:9000".to_owned(),
            forge_dir: Some(PathBuf::from("/srv/my forge")),
            db: Some(PathBuf::from("/srv/anvil.db")),
        };
        let svc = Service::new(
            serve_job(Path::new("/bin/anvil"), &a, &home)?,
            &env(&home, &Calls::default()),
        );
        let st = svc.status()?;
        assert_eq!(st.files, Files::Missing);
        let fix =
            "fix: anvil --forge-dir '/srv/my forge' --db /srv/anvil.db timer install --bind 0.0.0.0:9000".to_owned();
        assert!(
            status_lines(&svc, &st, &a).contains(&fix),
            "{:?}",
            status_lines(&svc, &st, &a)
        );
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn install_refuses_other_contents_without_force() -> Result<()> {
        let home = temp("force")?;
        let svc = Service::new(
            serve_job(Path::new("/bin/anvil"), &args(), &home)?,
            &env(&home, &Calls::default()),
        );
        let (path, _) = svc.files().into_iter().next().context("one plist")?;
        std::fs::create_dir_all(path.parent().context("parent")?)?;
        std::fs::write(&path, "<plist>hand-written</plist>")?;
        let st = svc.status()?;
        assert_eq!(st.files, Files::Differs);
        let fix = "fix: anvil timer install --force --bind 127.0.0.1:7781".to_owned();
        assert!(status_lines(&svc, &st, &args()).contains(&fix));
        let err = install(&svc, false).err().context("refused")?;
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&path)?, "<plist>hand-written</plist>");
        install(&svc, true)?;
        assert_eq!(svc.status()?.files, Files::Same);
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[test]
    fn restart_only_touches_a_loaded_job() -> Result<()> {
        let home = temp("restart")?;
        let calls = Calls::default();
        let svc = Service::new(serve_job(Path::new("/bin/anvil"), &args(), &home)?, &env(&home, &calls));
        assert_eq!(restart_if_loaded(&svc)?, "dev.anvil.serve: not loaded; not restarted");
        let kicked = |c: &Calls| c.lock().is_ok_and(|c| c.iter().any(|l| l.contains("kickstart")));
        assert!(!kicked(&calls));
        install(&svc, false)?;
        assert_eq!(restart_if_loaded(&svc)?, "dev.anvil.serve: restarted (pid 42)");
        assert!(kicked(&calls));
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }
}
