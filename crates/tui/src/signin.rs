//! Apple's sign-in window whenever Prestissimo finds it is not signed in: no token yet, or Apple
//! refused the one it has (it expired, or the user signed out elsewhere). `prestissimo signin` runs
//! the window in a process of its own; [`request`] starts that process and reports how it ended.
//!
//! Only one sign-in window is ever open (a named mutex). A request that finds one open waits for
//! it to close and then reports whether a new token was saved, so every part of the player that
//! needed the sign-in hears the outcome. When the user closes the window without signing in,
//! background jobs (library sync, a catalogue search, an AI client's search) stay quiet for
//! [`QUIET_AFTER_DECLINE`]; the user's own next play opens it again at once.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Who asks for the sign-in window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// The user, through a play or the first start: always opens the window.
    User,
    /// A background job: keeps quiet for a while after the user closed a window.
    Background,
}

/// How a sign-in request ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finished {
    /// A token Apple accepted is saved.
    SignedIn,
    /// The user closed the window without signing in.
    Declined,
    /// A background request kept quiet (the user closed a window a short while ago).
    Quiet,
    /// The window could not be used (no WebView2, say); the message says why.
    Failed(String),
}

/// How long background requests stay quiet after the user closed the window unsigned.
pub const QUIET_AFTER_DECLINE: Duration = Duration::from_secs(10 * 60);

/// Exit codes of `prestissimo signin`.
pub const EXIT_SIGNED_IN: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_DECLINED: i32 = 2;
pub const EXIT_ALREADY_OPEN: i32 = 3;
pub const EXIT_QUIET: i32 = 4;

const MUTEX: &str = "prestissimo-signin";

/// What an exit code of `prestissimo signin` means (`None`: it was killed). `ALREADY_OPEN` is
/// resolved by the caller, which waits for that window first.
pub fn finished_from_exit(code: Option<i32>) -> Finished {
    match code {
        Some(EXIT_SIGNED_IN) => Finished::SignedIn,
        Some(EXIT_DECLINED) => Finished::Declined,
        Some(EXIT_QUIET) => Finished::Quiet,
        Some(EXIT_FAILED) => Finished::Failed("Apple's sign-in window could not open; run `prestissimo setup --paste`".into()),
        other => Finished::Failed(format!("the sign-in window ended unexpectedly ({other:?})")),
    }
}

/// Whether a background request keeps quiet: the user closed a sign-in window less than
/// [`QUIET_AFTER_DECLINE`] ago.
pub fn quiet(now: SystemTime, declined_at: Option<SystemTime>) -> bool {
    declined_at.and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age < QUIET_AFTER_DECLINE)
}

fn declined_marker() -> PathBuf {
    crate::state::local_dir().join("signin-declined")
}

fn modified(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Starts the sign-in window (this program, `signin`) without a console window and calls `done`
/// with how it ended, on a thread of its own. Never blocks the caller.
pub fn request(trigger: Trigger, done: impl FnOnce(Finished) + Send + 'static) {
    let started = SystemTime::now();
    let _ = std::thread::Builder::new().name("sign-in".into()).spawn(move || {
        let outcome = (|| {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let mut cmd = Command::new(exe);
            cmd.arg("signin");
            if trigger == Trigger::Background {
                cmd.arg("--background");
            }
            cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: the sign-in is a window of its own
            }
            let code = cmd.spawn().and_then(|mut c| c.wait()).map_err(|e| e.to_string())?.code();
            Ok::<_, String>(if code == Some(EXIT_ALREADY_OPEN) {
                // Someone else's window: wait for it, then see whether a token was saved meanwhile.
                wait_for_window_to_close();
                let saved = crate::setup::token_path().ok().and_then(|p| modified(&p)).is_some_and(|m| m >= started);
                if saved {
                    Finished::SignedIn
                } else {
                    Finished::Declined
                }
            } else {
                finished_from_exit(code)
            })
        })();
        done(outcome.unwrap_or_else(Finished::Failed));
    });
}

/// `prestissimo signin [--background]`: Apple's sign-in window alone, for [`request`]. The exit
/// code says how it ended. Nothing is printed: it runs without a console.
pub fn signin_command(args: &[String]) -> i32 {
    let background = args.iter().any(|a| a == "--background");
    let Some(_window) = OneWindow::acquire() else { return EXIT_ALREADY_OPEN };
    let marker = declined_marker();
    if background && quiet(SystemTime::now(), modified(&marker)) {
        return EXIT_QUIET;
    }
    let Ok(path) = crate::setup::token_path() else { return EXIT_FAILED };
    let validator: crate::login::Validator = Arc::new(crate::setup::apple_check);
    let mut save = |token: &str| crate::setup::save_token(&path, token);
    let mut sink = std::io::sink();
    match crate::login::sign_in(&crate::login::Config::apple(), Some(validator), &mut save, &mut sink) {
        Ok(crate::login::Outcome::Saved { .. }) => {
            let _ = std::fs::remove_file(&marker);
            EXIT_SIGNED_IN
        }
        Ok(crate::login::Outcome::Unchecked { token, .. }) => {
            // Apple could not be asked about it (offline for a moment): keep it; the next play
            // checks it, and a refusal brings the window back.
            if crate::setup::save_token(&path, token.as_str()).is_ok() {
                let _ = std::fs::remove_file(&marker);
                EXIT_SIGNED_IN
            } else {
                EXIT_FAILED
            }
        }
        Ok(crate::login::Outcome::Cancelled) => {
            if let Some(dir) = marker.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&marker, b"");
            EXIT_DECLINED
        }
        Ok(crate::login::Outcome::Unavailable(_)) | Err(_) => EXIT_FAILED,
    }
}

fn mutex_name() -> Vec<u16> {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let safe: String = user.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!("Local\\{MUTEX}-{safe}").encode_utf16().chain(Some(0)).collect()
}

/// Holds the "one sign-in window" mutex while the window is open.
struct OneWindow(windows::Win32::Foundation::HANDLE);

impl OneWindow {
    fn acquire() -> Option<OneWindow> {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;
        let name = mutex_name();
        // SAFETY: a named mutex owned by this thread; the name is NUL-terminated UTF-16.
        let h = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) }.ok()?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            let _ = unsafe { CloseHandle(h) };
            return None;
        }
        Some(OneWindow(h))
    }
}

impl Drop for OneWindow {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::ReleaseMutex;
        // SAFETY: the handle is ours and still open.
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// Waits until no sign-in window is open (its process released the mutex or exited).
fn wait_for_window_to_close() {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenMutexW, ReleaseMutex, WaitForSingleObject, INFINITE, SYNCHRONIZATION_SYNCHRONIZE};
    let name = mutex_name();
    // SAFETY: opening, waiting on, releasing and closing a named mutex; the name is NUL-terminated.
    unsafe {
        if let Ok(h) = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) {
            // Owning it (released or abandoned) means the window is gone; hand it straight back.
            let _ = WaitForSingleObject(h, INFINITE);
            let _ = ReleaseMutex(h);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_say_how_the_window_ended() {
        assert_eq!(finished_from_exit(Some(EXIT_SIGNED_IN)), Finished::SignedIn);
        assert_eq!(finished_from_exit(Some(EXIT_DECLINED)), Finished::Declined);
        assert_eq!(finished_from_exit(Some(EXIT_QUIET)), Finished::Quiet);
        assert!(matches!(finished_from_exit(Some(EXIT_FAILED)), Finished::Failed(m) if m.contains("--paste")));
        assert!(matches!(finished_from_exit(None), Finished::Failed(_)));
    }

    #[test]
    fn background_requests_stay_quiet_only_for_a_while_after_a_decline() {
        let now = SystemTime::now();
        assert!(!quiet(now, None), "never declined");
        assert!(quiet(now, Some(now - Duration::from_secs(60))), "declined a minute ago");
        assert!(!quiet(now, Some(now - QUIET_AFTER_DECLINE - Duration::from_secs(1))), "long ago");
        assert!(!quiet(now, Some(now + Duration::from_secs(60))), "a clock that went back never silences it forever");
    }

    #[test]
    fn one_window_at_a_time() {
        // A private mutex name for the test: USERNAME is read per call.
        let first = OneWindow::acquire().expect("the first window gets the lock");
        // A second acquire from another thread (mutexes are re-entrant per thread).
        let second = std::thread::spawn(|| OneWindow::acquire().is_some()).join().unwrap();
        assert!(!second, "a second window is refused while the first is open");
        drop(first);
        let third = std::thread::spawn(|| OneWindow::acquire().map(drop).is_some()).join().unwrap();
        assert!(third, "after the first closes, the next one may open");
    }
}
