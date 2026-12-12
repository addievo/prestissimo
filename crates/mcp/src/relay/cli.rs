//! `prestissimo-relay`'s command line. Windows starts it at sign-in (the `prestissimo-relay` value of
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) and `prestissimo connect claude-web` starts it and
//! calls its admin commands; nobody needs to run it by hand. It has no window, so its admin
//! commands answer on standard output only when that is redirected (as `prestissimo connect` does).
//!
//! - `prestissimo-relay`: keeps the link up; one per user (the mutex [`sys::instance_name`]); ends when
//!   relay.json is removed. Exit 0, or 1 when relay.json can be read by other accounts.
//! - `prestissimo-relay status`: prints `{"linked":bool,"grants":number}` from the Worker.
//! - `prestissimo-relay revoke-all`: signs out every AI client; prints `{"revoked":number}`.
//!
//! Admin exit codes: 0 done, 1 failed (the reason on standard error), 3 not set up (no
//! relay.json).

use super::config::{self, NotPrivate, RelayConfig};
use super::link::{self, Admin, Ended, LinkSettings};
use super::log::{self, Log};
use super::sys;
use crate::server::AmServer;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

pub const USAGE: &str = "\
prestissimo-relay links this PC to your own prestissimo relay Worker, so claude.ai can use prestissimo.
Windows starts it when you sign in, and `prestissimo connect claude-web` sets it up; it has no window.

  prestissimo-relay              keep the link up (one per user; it stops when relay.json is removed)
  prestissimo-relay status       print the Worker's {\"linked\": ..., \"grants\": ...}
  prestissimo-relay revoke-all   sign out every AI client; print {\"revoked\": ...}
";

/// Exit code of an admin command without a relay.json.
pub const EXIT_NOT_SET_UP: u8 = 3;

pub fn main(args: &[String]) -> ExitCode {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["run"] => run(),
        ["status"] => admin_command(Admin::Status),
        ["revoke-all"] => admin_command(Admin::RevokeAll),
        ["-h" | "--help" | "help"] => {
            let _ = write!(std::io::stdout(), "{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            let _ = write!(std::io::stderr(), "{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run() -> ExitCode {
    let log = log::default_path().map(Log::new).unwrap_or_else(Log::off);
    // There is no console to tell: a panic goes to the log (its place in the code and its
    // message; nothing here ever formats a secret or a message body into one).
    if let Some(path) = log.path().map(Path::to_path_buf) {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            Log::new(path.clone()).line(&format!("prestissimo-relay stopped on an internal error: {info}"));
            default(info);
        }));
    }
    let path = match config::default_path() {
        Ok(p) => p,
        Err(e) => {
            log.line(&format!("{e:#}"));
            return ExitCode::FAILURE;
        }
    };
    let _instance = match sys::single_instance(&sys::instance_name()) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            log.line("prestissimo-relay is already running for this account");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            log.line(&format!("cannot tell whether prestissimo-relay already runs: {e}"));
            return ExitCode::FAILURE;
        }
    };
    log.line(&format!("prestissimo-relay {} started", env!("CARGO_PKG_VERSION")));
    match run_with(&path, AmServer::real(), &LinkSettings::default(), &log) {
        Ok(Ended::Removed) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Keeps the link for the relay.json at `path` until it is removed: a watch on its folder, a
/// runtime with two workers (tools run on blocking threads of their own), [`link::run_link`].
/// It stops at once only without a relay.json, or with one other accounts can read; a relay.json
/// that cannot be read yet (a scanner holding it, a roaming AppData not reachable yet at
/// sign-in) is tried again on the backoff schedule, as it is once linked.
pub fn run_with(path: &Path, server: AmServer, settings: &LinkSettings, log: &Log) -> anyhow::Result<Ended> {
    match config::load(path) {
        Ok(Some(_)) => {}
        Ok(None) => {
            log.line("there is no relay.json (run `prestissimo connect claude-web`): nothing to do");
            return Ok(Ended::Removed);
        }
        Err(e) if e.downcast_ref::<NotPrivate>().is_some() => {
            log.line(&format!("{e:#}"));
            return Err(e);
        }
        // run_link says why in the log, and tries again.
        Err(_) => {}
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let result = runtime.block_on(async {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let folder = path.parent().unwrap_or(Path::new("."));
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(config::FILE_NAME);
        let watcher = match sys::watch(folder, name, move || {
            let _ = tx.send(());
        }) {
            Ok(w) => Some(w),
            Err(e) => {
                log.line(&format!("relay.json is checked on each link only ({e})"));
                None
            }
        };
        let changes = watcher.as_ref().map(|_| rx);
        let ended = link::run_link(path, &server, settings, changes, log).await;
        drop(watcher);
        ended
    });
    // A tool stuck on a pipe or the network must not keep the process alive.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

fn admin_command(what: Admin) -> ExitCode {
    let mut err = std::io::stderr();
    let config = match config::default_path().and_then(|p| config::load(&p)) {
        Ok(Some(c)) => c,
        Ok(None) => {
            let _ = writeln!(err, "claude.ai is not set up on this PC: run `prestissimo connect claude-web`.");
            return ExitCode::from(EXIT_NOT_SET_UP);
        }
        Err(e) => {
            let _ = writeln!(err, "{e:#}");
            return ExitCode::FAILURE;
        }
    };
    admin_to(&config, what, &mut std::io::stdout(), &mut err)
}

/// Runs an admin call and prints its answer as one line of JSON.
pub fn admin_to(config: &RelayConfig, what: Admin, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    match link::admin(config, what) {
        Ok(answer) => {
            let _ = writeln!(out, "{answer}");
            let _ = out.flush();
            ExitCode::SUCCESS
        }
        Err(e) => {
            let _ = writeln!(err, "{e:#}");
            ExitCode::FAILURE
        }
    }
}
