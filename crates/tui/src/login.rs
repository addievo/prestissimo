//! `prestissimo setup`'s sign-in window: Apple's own web sign-in for music.apple.com, in a small window
//! hosting Microsoft Edge WebView2 (part of Windows 11).
//!
//! The window opens https://music.apple.com/login, the web app's route that shows Apple's sign-in
//! at once. Otherwise it is a plain browser for Apple's pages, popups included: Apple's sign-in
//! may open one and talk to it through `window.opener`, so a popup gets a real window of its own.
//! Once the user is signed in, music.apple.com keeps the `media-user-token` cookie. It is read
//! through WebView2's cookie manager when a page finishes loading and once a second while the
//! window is open, checked with Apple Music on a worker thread (the window stays responsive),
//! saved, and the window closes.
//!
//! What the window never does: go anywhere but Apple's hosts at the top level (other navigations
//! and popups are refused), offer developer tools or a context menu, open a remote debugging port,
//! or use the user's Edge profile. Its browser profile lives in `%LOCALAPPDATA%\prestissimo\login-webview`
//! and is deleted once the window has closed: the saved token is the only credential kept.
//!
//! Only `prestissimo setup` opens the window; the player never uses a webview. The WebView2 loader is
//! linked in statically and runs only from [`sign_in`].

use crate::setup::{clean_token, Secret};
use prestissimo_apple::TokenStatus;
use anyhow::Result;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The cookie music.apple.com keeps the token in.
pub(crate) const TOKEN_COOKIE: &str = "media-user-token";
/// The web app's sign-in route: it opens Apple's sign-in right away.
const START_URL: &str = "https://music.apple.com/login";
/// Whose cookies hold the token.
const COOKIE_URL: &str = "https://music.apple.com/";
const COOKIE_HOST: &str = "music.apple.com";
/// The window's title.
pub(crate) const TITLE: &str = "Sign in to Apple Music";
/// Apple's sites, each with all its subdomains: Apple Music and Apple's account and sign-in pages
/// (apple.com, icloud.com), and the CDNs Apple's pages load from. The only hosts the window goes to
/// at the top level, and only over https.
const APPLE_DOMAINS: &[&str] = &["apple.com", "icloud.com", "mzstatic.com", "cdn-apple.com"];
/// The window's size in logical pixels: it scales with the display.
const WIDTH: i32 = 480;
const HEIGHT: i32 = 720;
/// GetAvailableCoreWebView2BrowserVersionString's answer when no WebView2 runtime is installed:
/// HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND).
const NO_RUNTIME_CODE: i32 = 0x8007_0002_u32 as i32;
const NO_RUNTIME: &str =
    "Apple's sign-in window needs the Microsoft Edge WebView2 Runtime, which is not installed, so prestissimo asks for the token instead.";

/// Asks Apple Music about a token (a fake in tests). It runs on a worker thread.
pub(crate) type Validator = Arc<dyn Fn(&str) -> Result<TokenStatus> + Send + Sync>;

/// How the sign-in ended.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// The token was saved. `storefront` is the one Apple Music named; None when Apple Music was
    /// not asked (`--no-check`).
    Saved { storefront: Option<String> },
    /// Esc, the window closed, or Ctrl+C in the terminal: nothing was saved.
    Cancelled,
    /// Apple Music could not be asked about the token (offline, say): the caller asks whether to
    /// save it anyway. `why` never contains the token.
    Unchecked { token: Secret, why: String },
    /// The window could not be used: one plain sentence why. Nothing was saved.
    Unavailable(String),
}

/// Where the window may go at the top level.
#[derive(Clone, Debug)]
pub(crate) struct AllowList {
    /// Hosts allowed with all their subdomains, over https on the default port.
    domains: Vec<String>,
    /// Exact origins allowed besides: (scheme, host, port). Only the tests' local server.
    origins: Vec<(String, String, u16)>,
}

impl AllowList {
    /// Apple's hosts.
    pub(crate) fn apple() -> AllowList {
        AllowList { domains: APPLE_DOMAINS.iter().map(|d| d.to_string()).collect(), origins: Vec::new() }
    }

    /// A local test server over plain http, and nothing else.
    #[cfg(test)]
    pub(crate) fn local(port: u16) -> AllowList {
        AllowList { domains: Vec::new(), origins: vec![("http".into(), "127.0.0.1".into(), port)] }
    }

    /// Whether a top-level page may load `url`.
    pub(crate) fn allows(&self, url: &str) -> bool {
        let Some((scheme, host, port)) = origin_of(url) else { return false };
        if self.origins.iter().any(|(s, h, p)| *s == scheme && *h == host && Some(*p) == port) {
            return true;
        }
        scheme == "https"
            && matches!(port, None | Some(443))
            && self.domains.iter().any(|d| host == *d || host.strip_suffix(d.as_str()).is_some_and(|sub| sub.ends_with('.')))
    }
}

/// Whether a top-level navigation (or a popup) may go to `url`: a host on the allow-list, or the
/// empty page a script opens before it fills it.
pub(crate) fn navigation_allowed(url: &str, allow: &AllowList) -> bool {
    url == "about:blank" || allow.allows(url)
}

/// The scheme and host (both lower case) and the port of an absolute `scheme://host[:port]` URL.
/// None for anything else: user info (`user@host`), an empty or odd host (an IPv6 literal, percent
/// escapes, spaces, a trailing dot), a port that is no number.
fn origin_of(url: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() || !scheme.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    // Browsers end the host at a backslash too.
    let authority = &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())];
    if authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port.parse::<u16>().ok()?)),
        None => (authority, None),
    };
    let fine = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    if host.is_empty() || host.ends_with('.') || !host.bytes().all(fine) {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), host.to_ascii_lowercase(), port))
}

/// A cookie as WebView2's cookie manager reports it.
pub(crate) struct Cookie {
    pub name: String,
    pub value: Secret,
    /// `music.apple.com` for a host-only cookie; `.apple.com` (a leading dot) for a domain cookie.
    pub domain: String,
    /// Seconds since 1970. Not used for a session cookie.
    pub expires: f64,
    pub session: bool,
}

/// How closely a cookie's domain fits `host` (lower case): None when the cookie does not apply to
/// it at all; a host-only cookie for exactly `host` ranks above every domain cookie.
fn domain_fit(domain: &str, host: &str) -> Option<usize> {
    let domain = domain.to_ascii_lowercase();
    match domain.strip_prefix('.') {
        // A domain cookie: the domain itself and every subdomain. Never for a whole top-level
        // domain (`.com`): browsers refuse to keep those.
        Some(d) => (d.contains('.') && (host == d || host.strip_suffix(d).is_some_and(|sub| sub.ends_with('.')))).then_some(d.len()),
        // A host-only cookie: that host alone.
        None => (domain == host).then_some(usize::MAX),
    }
}

/// The token among `cookies`, as a browser would send it to `host`: the `media-user-token` cookie
/// that applies to the host, has not expired and passes `prestissimo setup`'s token check (empty or
/// malformed values never do). The most specific one wins.
pub(crate) fn pick_token(cookies: &[Cookie], host: &str, now: f64) -> Option<Secret> {
    cookies
        .iter()
        .filter(|c| c.name == TOKEN_COOKIE)
        .filter(|c| c.session || c.expires < 0.0 || c.expires > now)
        .filter_map(|c| Some((domain_fit(&c.domain, host)?, clean_token(c.value.as_str()).ok()?)))
        .max_by_key(|(fit, _)| *fit)
        .map(|(_, token)| Secret::from(token.to_string()))
}

/// Seconds since 1970, as cookie expiry times are given.
fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Whether the window can open, from what WebView2's loader says about the installed runtime: its
/// version, or an error code. None when it can; otherwise why not, as one plain sentence.
pub(crate) fn runtime_problem(answer: std::result::Result<String, i32>) -> Option<String> {
    match answer {
        Ok(version) if !version.trim().is_empty() => None,
        Ok(_) => Some(NO_RUNTIME.into()),
        Err(code) if code == NO_RUNTIME_CODE => Some(NO_RUNTIME.into()),
        Err(code) => Some(window_failed(&format!("WebView2 answered 0x{:08X}", code as u32))),
    }
}

/// One plain sentence for a window that could not open.
fn window_failed(why: &str) -> String {
    format!("Apple's sign-in window could not open ({why}), so prestissimo asks for the token instead.")
}

/// One plain sentence for a window that stopped working while it was open.
fn window_stopped(why: &str) -> String {
    format!("Apple's sign-in window stopped working ({why}), so prestissimo asks for the token instead.")
}

/// What the sign-in window uses: where it starts, whose cookie it reads, where it may go and
/// where its browser profile lives.
pub(crate) struct Config {
    pub start_url: String,
    pub cookie_url: String,
    /// The host of `cookie_url`, lower case.
    pub cookie_host: String,
    pub allow: AllowList,
    /// Created for the sign-in and deleted afterwards (also before, should an earlier run have
    /// left one behind).
    pub user_data: PathBuf,
}

impl Config {
    /// Apple Music's sign-in, with the profile in `%LOCALAPPDATA%\prestissimo\login-webview`.
    pub(crate) fn apple() -> Config {
        Config {
            start_url: START_URL.into(),
            cookie_url: COOKIE_URL.into(),
            cookie_host: COOKIE_HOST.into(),
            allow: AllowList::apple(),
            user_data: crate::state::local_dir().join("login-webview"),
        }
    }
}

/// Opens the sign-in window and waits until a token is saved, the user cancels or the window
/// cannot go on. `check` asks Apple Music about a token (None saves it without asking); `save`
/// stores it. Notes go to `out` (never the token). Runs a Windows message loop on this thread.
pub(crate) fn sign_in(cfg: &Config, check: Option<Validator>, save: &mut dyn FnMut(&str) -> Result<()>, out: &mut dyn Write) -> Result<Outcome> {
    #[cfg(windows)]
    {
        window::sign_in(cfg, check, save, out)
    }
    #[cfg(not(windows))]
    {
        let _ = (cfg, check, save, out);
        Ok(Outcome::Unavailable("Apple's sign-in window is there only on Windows, so prestissimo asks for the token instead.".into()))
    }
}

#[cfg(windows)]
mod window {
    use super::{navigation_allowed, now, pick_token, runtime_problem, window_failed, window_stopped, AllowList, Config, Cookie, Outcome, Validator};
    use super::{HEIGHT, TITLE, TOKEN_COOKIE, WIDTH};
    use crate::setup::{scrub, Secret};
    use prestissimo_apple::TokenStatus;
    use anyhow::{anyhow, Result};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::io::Write;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        CreateCoreWebView2EnvironmentWithOptions, GetAvailableCoreWebView2BrowserVersionString, ICoreWebView2, ICoreWebView2CookieList,
        ICoreWebView2CookieManager, ICoreWebView2Controller, ICoreWebView2Environment, ICoreWebView2Environment5,
        ICoreWebView2EnvironmentOptions, ICoreWebView2NewWindowRequestedEventArgs, ICoreWebView2Settings4, ICoreWebView2_2, ICoreWebView2_4,
        COREWEBVIEW2_KEY_EVENT_KIND, COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
        COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED, COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
    };
    use webview2_com::{
        AcceleratorKeyPressedEventHandler, BrowserProcessExitedEventHandler, CoreWebView2EnvironmentOptions,
        CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler, DownloadStartingEventHandler,
        GetCookiesCompletedHandler,
        NavigationCompletedEventHandler, NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler,
        WindowCloseRequestedEventHandler,
    };
    use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{E_FAIL, E_POINTER, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, COLOR_WINDOW, HBRUSH, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::HiDpi::{
        AdjustWindowRectExForDpi, GetDpiForWindow, SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetForegroundWindow, GetMessageW,
        GetWindowRect, GetWindowThreadProcessId, KillTimer, LoadCursorW, MsgWaitForMultipleObjects, PeekMessageW, PostMessageW,
        RegisterClassExW, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, IDC_ARROW, MSG, PM_REMOVE,
        QS_ALLINPUT, SWP_NOACTIVATE, SWP_NOZORDER, SW_SHOWNORMAL, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DPICHANGED, WM_KEYDOWN, WM_MOVE,
        WM_SETFOCUS, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
    };

    /// The window class of the sign-in window and its popups.
    pub(crate) const CLASS: PCWSTR = w!("prestissimo-sign-in");
    /// Posted by the token check's thread when Apple Music has answered: it wakes the loop.
    const WM_CHECKED: u32 = WM_APP + 1;
    const POLL_TIMER: usize = 1;
    /// How often the cookies are read while the window is open.
    const POLL_EVERY_MS: u32 = 1000;
    /// How long the closed window's browser processes get to exit and let go of the profile.
    const EXIT_WAIT: Duration = Duration::from_secs(5);
    /// Then how long deleting the profile is retried, should a file still be held.
    const DELETE_RETRY: Duration = Duration::from_secs(3);
    const VK_ESCAPE: u32 = 0x1B;
    /// WebView2 takes its runtime, its profile folder and extra browser arguments (a remote
    /// debugging port, say) from these environment variables when they are set. The sign-in window
    /// uses the installed runtime, its own profile and no extra arguments, whatever they say.
    const WEBVIEW2_OVERRIDES: &[&str] = &[
        "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
        "WEBVIEW2_BROWSER_EXECUTABLE_FOLDER",
        "WEBVIEW2_USER_DATA_FOLDER",
        "WEBVIEW2_RELEASE_CHANNEL_PREFERENCE",
        "WEBVIEW2_CHANNEL_SEARCH_KIND",
        "WEBVIEW2_PIPE_FOR_SCRIPT_DEBUGGER",
    ];

    /// A window and the WebView2 in it.
    struct Host {
        hwnd: HWND,
        controller: ICoreWebView2Controller,
    }

    /// What the window's callbacks report to the loop.
    enum Ev {
        /// Time to read the cookies: a page finished loading, or a second went by.
        Poll,
        /// The cookies were read: the token among them, if there is one.
        Cookies(Option<Secret>),
        /// Close this window: the main window cancels the sign-in, a popup just closes.
        Close(HWND),
        /// The window cannot go on.
        Failed(String),
    }

    /// The sign-in's state that the callbacks share (all on this thread).
    struct Shared {
        main: HWND,
        allow: AllowList,
        /// The main window first (once its WebView2 is up), then any popups.
        hosts: RefCell<Vec<Host>>,
        /// Taken when the window closes; popups need it to open.
        env: RefCell<Option<ICoreWebView2Environment>>,
        events: RefCell<VecDeque<Ev>>,
        /// A cookie read is under way.
        reading: Cell<bool>,
    }

    impl Shared {
        fn push(&self, ev: Ev) {
            self.events.borrow_mut().push_back(ev);
        }

        fn pop(&self) -> Option<Ev> {
            self.events.borrow_mut().pop_front()
        }

        fn controller_of(&self, hwnd: HWND) -> Option<ICoreWebView2Controller> {
            self.hosts.try_borrow().ok()?.iter().find(|h| h.hwnd == hwnd).map(|h| h.controller.clone())
        }
    }

    thread_local! {
        /// The sign-in running on this thread, for the window procedure.
        static CURRENT: RefCell<Option<Rc<Shared>>> = const { RefCell::new(None) };
    }

    fn current() -> Option<Rc<Shared>> {
        CURRENT.with(|c| c.try_borrow().ok().and_then(|c| c.clone()))
    }

    pub(super) fn sign_in(cfg: &Config, check: Option<Validator>, save: &mut dyn FnMut(&str) -> Result<()>, out: &mut dyn Write) -> Result<Outcome> {
        for var in WEBVIEW2_OVERRIDES {
            if std::env::var_os(var).is_some() {
                std::env::remove_var(var);
            }
        }
        if let Some(why) = runtime_problem(installed_runtime()) {
            return Ok(Outcome::Unavailable(why));
        }
        // SAFETY: balanced by CoUninitialize below when it succeeds (S_FALSE included).
        let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if com.is_err() {
            return Ok(Outcome::Unavailable(window_failed(&windows::core::Error::from(com).message())));
        }
        // A profile an earlier run could not delete: the sign-in starts from a clean one. Its
        // folder is made here, parents included: the first `prestissimo setup` often comes before
        // anything else made `%LOCALAPPDATA%\prestissimo`. It is deleted again below, however the
        // sign-in ends.
        let _ = std::fs::remove_dir_all(&cfg.user_data);
        let _ = std::fs::create_dir_all(&cfg.user_data);
        // Sharp on every display. Only `prestissimo setup` gets here, so the player is not affected; the
        // process-wide call fails harmlessly when the process already has windows (tests), and
        // the thread-wide one covers that.
        // SAFETY: plain calls; the thread's old setting is put back below.
        let old_dpi = unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
        };
        let result = open_and_run(cfg, check, save, out);
        // SAFETY: as above.
        unsafe {
            if !old_dpi.is_invalid() {
                SetThreadDpiAwarenessContext(old_dpi);
            }
            CoUninitialize();
        }
        remove_profile(&cfg.user_data);
        result
    }

    /// The installed WebView2 runtime's version, or the loader's error code.
    fn installed_runtime() -> std::result::Result<String, i32> {
        let mut version = PWSTR::null();
        // SAFETY: an out pointer to a local; the string is taken (and freed) right away.
        match unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) } {
            Ok(()) => Ok(take_string(|p| {
                // SAFETY: hands over the string the call above allocated.
                unsafe { *p = version };
                Ok(())
            })
            .unwrap_or_default()),
            Err(e) => Err(e.code().0),
        }
    }

    /// Deletes the window's browser profile. Right after the window closes a WebView2 process may
    /// still hold a file in it for a moment, so it is retried briefly; then it is left alone
    /// (the next `prestissimo setup` deletes it before it starts).
    fn remove_profile(dir: &Path) {
        let until = Instant::now() + DELETE_RETRY;
        loop {
            match std::fs::remove_dir_all(dir) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => return,
            }
        }
    }

    /// Opens the window, runs it until the sign-in ends and closes it again, waiting (briefly)
    /// for its browser processes to exit so that the profile can be deleted.
    fn open_and_run(cfg: &Config, check: Option<Validator>, save: &mut dyn FnMut(&str) -> Result<()>, out: &mut dyn Write) -> Result<Outcome> {
        let main = match register_class().and_then(|()| create_window(None, (WIDTH, HEIGHT))) {
            Ok(hwnd) => hwnd,
            Err(e) => return Ok(Outcome::Unavailable(window_failed(&e.message()))),
        };
        let shared = Rc::new(Shared {
            main,
            allow: cfg.allow.clone(),
            hosts: RefCell::new(Vec::new()),
            env: RefCell::new(None),
            events: RefCell::new(VecDeque::new()),
            reading: Cell::new(false),
        });
        CURRENT.with(|c| *c.borrow_mut() = Some(shared.clone()));
        let ctrl_c = CtrlC::catch(main);
        let exited = Rc::new(Cell::new(false));
        let env = create_environment(&cfg.user_data, &exited);
        let result = match &env {
            Err(e) => Ok(Outcome::Unavailable(window_failed(&e.message()))),
            Ok(env) => {
                *shared.env.borrow_mut() = Some(env.clone());
                match open_main(&shared, env, cfg) {
                    Err(e) => Ok(Outcome::Unavailable(window_failed(&e.message()))),
                    Ok(cookies) => run(&shared, &cookies, cfg, check, save, out),
                }
            }
        };
        drop(ctrl_c);
        close_all(&shared);
        if env.is_ok() {
            wait_for_exit(&exited);
        }
        drop(env);
        CURRENT.with(|c| c.borrow_mut().take());
        result
    }

    /// The main window's WebView2: set up, on its way to the start page, shown in front. Returns
    /// its cookie manager.
    fn open_main(shared: &Rc<Shared>, env: &ICoreWebView2Environment, cfg: &Config) -> windows::core::Result<ICoreWebView2CookieManager> {
        let main = shared.main;
        let controller = create_controller(env, main)?;
        // SAFETY: COM calls on live objects, on the thread that created them.
        unsafe {
            let webview = controller.CoreWebView2()?;
            configure(shared, main, &controller, &webview, false)?;
            let cookies = webview.cast::<ICoreWebView2_2>()?.CookieManager()?;
            shared.hosts.borrow_mut().push(Host { hwnd: main, controller: controller.clone() });
            webview.Navigate(&HSTRING::from(cfg.start_url.as_str()))?;
            show(main, &controller);
            SetTimer(Some(main), POLL_TIMER, POLL_EVERY_MS, None);
            Ok(cookies)
        }
    }

    /// The loop: sleeps in GetMessageW until something happens, then deals with what the
    /// callbacks reported and with Apple Music's answer.
    fn run(
        shared: &Rc<Shared>,
        cookies: &ICoreWebView2CookieManager,
        cfg: &Config,
        check: Option<Validator>,
        save: &mut dyn FnMut(&str) -> Result<()>,
        out: &mut dyn Write,
    ) -> Result<Outcome> {
        let url = HSTRING::from(cfg.cookie_url.as_str());
        let host: Rc<str> = cfg.cookie_host.to_ascii_lowercase().into();
        let (answers_tx, answers) = mpsc::channel::<(Secret, Result<TokenStatus>)>();
        // A token is with Apple Music now.
        let mut checking = false;
        // The last token Apple Music refused: not asked about again.
        let mut refused: Option<Secret> = None;
        loop {
            while let Some(ev) = shared.pop() {
                match ev {
                    Ev::Poll if !checking => read_cookies(shared, cookies, &url, &host),
                    Ev::Poll => {}
                    Ev::Cookies(Some(token)) if !checking && refused.as_ref().is_none_or(|r| r.as_str() != token.as_str()) => match &check {
                        None => {
                            save(token.as_str())?;
                            return Ok(Outcome::Saved { storefront: None });
                        }
                        Some(check) => {
                            checking = true;
                            let _ = writeln!(out, "Signed in. Checking the token with Apple Music...");
                            let _ = out.flush();
                            let (check, tx, main) = (check.clone(), answers_tx.clone(), shared.main.0 as isize);
                            std::thread::Builder::new().name("token-check".into()).spawn(move || {
                                let answer = check(token.as_str());
                                let _ = tx.send((token, answer));
                                // SAFETY: posting to a window that may be gone already is harmless.
                                let _ = unsafe { PostMessageW(Some(HWND(main as *mut c_void)), WM_CHECKED, WPARAM(0), LPARAM(0)) };
                            })?;
                        }
                    },
                    Ev::Cookies(_) => {}
                    Ev::Close(hwnd) if hwnd == shared.main => return Ok(Outcome::Cancelled),
                    Ev::Close(hwnd) => close_popup(shared, hwnd),
                    Ev::Failed(why) => return Ok(Outcome::Unavailable(window_stopped(&why))),
                }
            }
            if let Ok((token, answer)) = answers.try_recv() {
                checking = false;
                match answer {
                    Ok(TokenStatus::Valid { storefront }) => {
                        save(token.as_str())?;
                        return Ok(Outcome::Saved { storefront: Some(storefront) });
                    }
                    Ok(TokenStatus::Refused { status }) => {
                        let _ = writeln!(
                            out,
                            "Apple Music refused the token this sign-in gave (HTTP {status}). Sign out and in again in the window, or press Esc to cancel."
                        );
                        let _ = out.flush();
                        refused = Some(token);
                    }
                    Err(e) => {
                        let why = scrub(&format!("{e:#}"), token.as_str());
                        return Ok(Outcome::Unchecked { token, why });
                    }
                }
                continue;
            }
            let mut msg = MSG::default();
            // SAFETY: an out pointer to a local; the message is dispatched as Windows expects.
            match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
                -1 => return Err(anyhow!("the sign-in window stopped getting messages: {}", windows::core::Error::from_thread())),
                // WM_QUIT: something asked this thread to stop.
                0 => return Ok(Outcome::Cancelled),
                _ => unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                },
            }
        }
    }

    /// Asks the cookie manager for the cookies of `url`, unless a read is under way. The answer
    /// arrives as [`Ev::Cookies`].
    fn read_cookies(shared: &Rc<Shared>, manager: &ICoreWebView2CookieManager, url: &HSTRING, host: &Rc<str>) {
        if shared.reading.replace(true) {
            return;
        }
        let (s, host) = (shared.clone(), host.clone());
        let handler = GetCookiesCompletedHandler::create(Box::new(move |result, list| {
            s.reading.set(false);
            let token = match (result, list) {
                (Ok(()), Some(list)) => pick_token(&token_cookies(&list), &host, now()),
                _ => None,
            };
            s.push(Ev::Cookies(token));
            Ok(())
        }));
        // SAFETY: a COM call on a live object with a NUL-terminated string that outlives it.
        if unsafe { manager.GetCookies(url, &handler) }.is_err() {
            shared.reading.set(false);
        }
    }

    /// The `media-user-token` cookies in a list. Other cookies' values are not even read.
    fn token_cookies(list: &ICoreWebView2CookieList) -> Vec<Cookie> {
        let mut n = 0u32;
        // SAFETY: COM calls on live objects with out pointers to locals.
        unsafe {
            if list.Count(&mut n).is_err() {
                return Vec::new();
            }
            (0..n)
                .filter_map(|i| {
                    let c = list.GetValueAtIndex(i).ok()?;
                    if take_string(|p| c.Name(p)).ok()? != TOKEN_COOKIE {
                        return None;
                    }
                    let value = take_secret(|p| c.Value(p)).ok()?;
                    let domain = take_string(|p| c.Domain(p)).ok()?;
                    let mut expires = 0f64;
                    c.Expires(&mut expires).ok()?;
                    let mut session = BOOL(0);
                    c.IsSession(&mut session).ok()?;
                    Some(Cookie { name: TOKEN_COOKIE.into(), value, domain, expires, session: session.as_bool() })
                })
                .collect()
        }
    }

    /// Calls a WebView2 getter that hands out a string it allocated, and takes the string.
    fn take_string(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> windows::core::Result<String> {
        take(get, |wide| String::from_utf16_lossy(wide))
    }

    /// [`take_string`] for a secret: built without reallocating (so no stray copies are left in
    /// freed memory), and WebView2's copy is overwritten before it is freed.
    fn take_secret(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> windows::core::Result<Secret> {
        take(get, |wide| {
            // At most three UTF-8 bytes per UTF-16 unit.
            let mut s = String::with_capacity(wide.len() * 3);
            s.extend(char::decode_utf16(wide.iter().copied()).map(|c| c.unwrap_or('\u{fffd}')));
            for unit in wide.iter_mut() {
                // SAFETY: a valid, exclusive reference.
                unsafe { std::ptr::write_volatile(unit, 0) };
            }
            Secret::from(s)
        })
    }

    fn take<T>(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>, read: impl FnOnce(&mut [u16]) -> T) -> windows::core::Result<T> {
        let mut p = PWSTR::null();
        get(&mut p)?;
        if p.is_null() {
            return Ok(read(&mut []));
        }
        // SAFETY: WebView2 handed out a NUL-terminated string allocated with CoTaskMemAlloc,
        // which is ours to free, once.
        unsafe {
            let value = read(std::slice::from_raw_parts_mut(p.0, p.len()));
            CoTaskMemFree(Some(p.0 as *const c_void));
            Ok(value)
        }
    }

    /// The WebView2 environment: the installed runtime, the sign-in's own profile, nothing else.
    /// `exited` turns true once its browser processes are gone (and the profile is free).
    fn create_environment(user_data: &Path, exited: &Rc<Cell<bool>>) -> windows::core::Result<ICoreWebView2Environment> {
        let options = CoreWebView2EnvironmentOptions::default();
        // SAFETY: the options object is not shared yet.
        unsafe {
            // Only this sign-in uses the profile; no single sign-on with the Windows account; no
            // extensions; no extra browser arguments.
            options.set_exclusive_user_data_folder_access(true);
            options.set_allow_single_sign_on_using_os_primary_account(false);
            options.set_are_browser_extensions_enabled(false);
            options.set_additional_browser_arguments(String::new());
        }
        let options: ICoreWebView2EnvironmentOptions = options.into();
        let folder = HSTRING::from(user_data);
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| {
                // SAFETY: the strings and objects outlive the call.
                unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, &options, &handler) }.map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |result, env| {
                let _ = tx.send(result.and_then(|()| env.ok_or_else(|| E_POINTER.into())));
                Ok(())
            }),
        )
        .map_err(com_error)?;
        let env = rx.recv().map_err(|_| windows::core::Error::from(E_FAIL))??;
        let exited = exited.clone();
        let mut token = 0i64;
        // SAFETY: COM calls on a live object.
        unsafe {
            env.cast::<ICoreWebView2Environment5>()?.add_BrowserProcessExited(
                &BrowserProcessExitedEventHandler::create(Box::new(move |_, _| {
                    exited.set(true);
                    Ok(())
                })),
                &mut token,
            )?;
        }
        Ok(env)
    }

    /// A WebView2 in `hwnd`, created synchronously (the loop pumps messages meanwhile).
    fn create_controller(env: &ICoreWebView2Environment, hwnd: HWND) -> windows::core::Result<ICoreWebView2Controller> {
        let env = env.clone();
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| {
                // SAFETY: a COM call on a live object.
                unsafe { env.CreateCoreWebView2Controller(hwnd, &handler) }.map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |result, controller| {
                let _ = tx.send(result.and_then(|()| controller.ok_or_else(|| E_POINTER.into())));
                Ok(())
            }),
        )
        .map_err(com_error)?;
        rx.recv().map_err(|_| windows::core::Error::from(E_FAIL))?
    }

    fn com_error(e: webview2_com::Error) -> windows::core::Error {
        match e {
            webview2_com::Error::WindowsError(e) => e,
            other => windows::core::Error::new(E_FAIL, format!("{other:?}")),
        }
    }

    /// Settings and event handlers of a WebView2 (the main window's, or a popup's): no developer
    /// tools, context menu, host objects or web messages; no password saving or autofill; no
    /// downloads; Apple's hosts only at the top level; Esc cancels; popups get windows of their own.
    fn configure(shared: &Rc<Shared>, hwnd: HWND, controller: &ICoreWebView2Controller, webview: &ICoreWebView2, popup: bool) -> windows::core::Result<()> {
        let mut token = 0i64;
        // SAFETY: COM calls on live objects, on the thread that created them.
        unsafe {
            let settings = webview.Settings()?;
            settings.SetAreDevToolsEnabled(false)?;
            settings.SetAreDefaultContextMenusEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetIsWebMessageEnabled(false)?;
            if let Ok(s) = settings.cast::<ICoreWebView2Settings4>() {
                let _ = s.SetIsPasswordAutosaveEnabled(false);
                let _ = s.SetIsGeneralAutofillEnabled(false);
            }
            // The window is there to sign in: it never saves a file.
            if let Ok(w) = webview.cast::<ICoreWebView2_4>() {
                w.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(|_, args| {
                        if let Some(args) = args {
                            args.SetCancel(true)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
            }
            let s = shared.clone();
            webview.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        let uri = take_string(|p| args.Uri(p)).unwrap_or_default();
                        if !navigation_allowed(&uri, &s.allow) {
                            args.SetCancel(true)?;
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let s = shared.clone();
            webview.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        open_popup(&s, &args);
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let s = shared.clone();
            controller.add_AcceleratorKeyPressed(
                &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        let (mut kind, mut key) = (COREWEBVIEW2_KEY_EVENT_KIND::default(), 0u32);
                        args.KeyEventKind(&mut kind)?;
                        args.VirtualKey(&mut key)?;
                        if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && key == VK_ESCAPE {
                            args.SetHandled(true)?;
                            s.push(Ev::Close(s.main));
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )?;
            let s = shared.clone();
            if popup {
                // `window.close()` in the popup.
                webview.add_WindowCloseRequested(
                    &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                        s.push(Ev::Close(hwnd));
                        Ok(())
                    })),
                    &mut token,
                )?;
            } else {
                webview.add_NavigationCompleted(
                    &NavigationCompletedEventHandler::create(Box::new(move |_, _| {
                        s.push(Ev::Poll);
                        Ok(())
                    })),
                    &mut token,
                )?;
                let s = shared.clone();
                webview.add_ProcessFailed(
                    &ProcessFailedEventHandler::create(Box::new(move |sender, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                        args.ProcessFailedKind(&mut kind)?;
                        if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                            s.push(Ev::Failed("its browser process stopped".into()));
                        } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                            || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
                        {
                            if let Some(webview) = sender {
                                let _ = webview.Reload();
                            }
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
            }
        }
        Ok(())
    }

    /// A page asked for a new window (`window.open`, a link with a target). An Apple page gets a
    /// popup of its own, in a window like the main one, so that `window.opener` works and the
    /// popup's navigations are held to the same hosts; anything else gets no window at all
    /// (`window.open` returns null).
    fn open_popup(shared: &Rc<Shared>, args: &ICoreWebView2NewWindowRequestedEventArgs) {
        // SAFETY: COM calls on live objects, on the thread that created them.
        unsafe {
            let refuse = || {
                let _ = args.SetHandled(true);
            };
            let uri = take_string(|p| args.Uri(p)).unwrap_or_default();
            let env = shared.env.borrow().clone();
            let Some(env) = env.filter(|_| navigation_allowed(&uri, &shared.allow)) else { return refuse() };
            let size = requested_size(args);
            let Ok(hwnd) = create_window(Some(shared.main), size) else { return refuse() };
            let Ok(deferral) = args.GetDeferral() else {
                let _ = DestroyWindow(hwnd);
                return refuse();
            };
            let (s, a, d) = (shared.clone(), args.clone(), deferral.clone());
            let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller| {
                let opened = (|| -> windows::core::Result<()> {
                    result?;
                    let controller = controller.as_ref().ok_or_else(|| windows::core::Error::from(E_POINTER))?;
                    if s.env.borrow().is_none() {
                        // The sign-in ended meanwhile.
                        return Err(E_FAIL.into());
                    }
                    let webview = controller.CoreWebView2()?;
                    configure(&s, hwnd, controller, &webview, true)?;
                    a.SetNewWindow(&webview)?;
                    a.SetHandled(true)?;
                    s.hosts.borrow_mut().push(Host { hwnd, controller: controller.clone() });
                    show(hwnd, controller);
                    Ok(())
                })();
                if opened.is_err() {
                    if let Some(controller) = &controller {
                        let _ = controller.Close();
                    }
                    let _ = a.SetHandled(true);
                    let _ = DestroyWindow(hwnd);
                }
                let _ = d.Complete();
                Ok(())
            }));
            if env.CreateCoreWebView2Controller(hwnd, &handler).is_err() {
                let _ = DestroyWindow(hwnd);
                refuse();
                let _ = deferral.Complete();
            }
        }
    }

    /// The size a page asked for its popup (`window.open(url, name, "width=...,height=...")`),
    /// in logical pixels; the main window's otherwise.
    fn requested_size(args: &ICoreWebView2NewWindowRequestedEventArgs) -> (i32, i32) {
        // SAFETY: COM calls on live objects with out pointers to locals.
        let asked = unsafe {
            (|| {
                let f = args.WindowFeatures().ok()?;
                let mut has = BOOL(0);
                f.HasSize(&mut has).ok()?;
                let (mut w, mut h) = (0u32, 0u32);
                f.Width(&mut w).ok()?;
                f.Height(&mut h).ok()?;
                has.as_bool().then_some((i32::try_from(w).ok()?, i32::try_from(h).ok()?))
            })()
        };
        asked.filter(|&(w, h)| w >= 200 && h >= 200).unwrap_or((WIDTH, HEIGHT))
    }

    fn close_popup(shared: &Shared, hwnd: HWND) {
        let host = {
            let mut hosts = shared.hosts.borrow_mut();
            hosts.iter().position(|h| h.hwnd == hwnd).map(|i| hosts.remove(i))
        };
        if let Some(host) = host {
            // SAFETY: closing a live WebView2 and destroying its window, on their thread.
            unsafe {
                let _ = host.controller.Close();
                let _ = DestroyWindow(host.hwnd);
            }
        }
    }

    /// Closes every WebView2 and window, popups first. The environment is let go of here too, so
    /// popups still on their way cannot open.
    fn close_all(shared: &Shared) {
        let hosts: Vec<Host> = shared.hosts.borrow_mut().drain(..).collect();
        shared.env.borrow_mut().take();
        // A token waiting in the queue goes away (its memory is cleared).
        shared.events.borrow_mut().clear();
        // SAFETY: closing live WebView2s and destroying their windows, on their thread.
        unsafe {
            let _ = KillTimer(Some(shared.main), POLL_TIMER);
            for host in hosts.iter().rev() {
                let _ = host.controller.Close();
            }
            for host in hosts.iter().rev() {
                let _ = DestroyWindow(host.hwnd);
            }
            let _ = DestroyWindow(shared.main);
        }
    }

    /// Pumps messages until the browser processes have exited, for at most [`EXIT_WAIT`].
    fn wait_for_exit(exited: &Cell<bool>) {
        let until = Instant::now() + EXIT_WAIT;
        let mut msg = MSG::default();
        while !exited.get() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            // SAFETY: waiting for and dispatching this thread's messages.
            unsafe {
                MsgWaitForMultipleObjects(None, false, left.as_millis().min(u32::MAX as u128) as u32, QS_ALLINPUT);
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    fn register_class() -> windows::core::Result<()> {
        // SAFETY: plain calls; the class's strings are static.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: HINSTANCE(instance.0),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut c_void),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassExW(&class) == 0 {
                let e = windows::core::Error::from_thread();
                // Registered by an earlier sign-in in this process.
                if e.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// A hidden window, `logical` pixels inside, centered on the monitor of the window in front
    /// (the terminal `prestissimo setup` runs in) or, for a popup, on its owner.
    fn create_window(owner: Option<HWND>, logical: (i32, i32)) -> windows::core::Result<HWND> {
        // SAFETY: plain calls with pointers to locals.
        unsafe {
            let near = owner.unwrap_or_else(|| GetForegroundWindow());
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let work = if GetMonitorInfoW(MonitorFromWindow(near, MONITOR_DEFAULTTOPRIMARY), &mut info).as_bool() {
                info.rcWork
            } else {
                RECT { left: 0, top: 0, right: 1280, bottom: 720 }
            };
            let instance = GetModuleHandleW(None)?;
            let title = HSTRING::from(TITLE);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS,
                &title,
                WS_OVERLAPPEDWINDOW,
                work.left,
                work.top,
                logical.0,
                logical.1,
                owner,
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )?;
            // The display's scale is known once the window is on it.
            let dpi = match GetDpiForWindow(hwnd) {
                0 => 96,
                dpi => dpi,
            };
            let scale = |v: i32| v.saturating_mul(dpi as i32) / 96;
            let mut frame = RECT { left: 0, top: 0, right: scale(logical.0), bottom: scale(logical.1) };
            let _ = AdjustWindowRectExForDpi(&mut frame, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0), dpi);
            let w = (frame.right - frame.left).min(work.right - work.left);
            let h = (frame.bottom - frame.top).min(work.bottom - work.top);
            let mut around = work;
            if let Some(owner) = owner {
                let _ = GetWindowRect(owner, &mut around);
            }
            let x = ((around.left + around.right - w) / 2).clamp(work.left, (work.right - w).max(work.left));
            let y = ((around.top + around.bottom - h) / 2).clamp(work.top, (work.bottom - h).max(work.top));
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            Ok(hwnd)
        }
    }

    /// Shows a window with its WebView2 filling it, in front, with the keyboard in the page.
    fn show(hwnd: HWND, controller: &ICoreWebView2Controller) {
        // SAFETY: plain calls on a live window and WebView2, on their thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            bring_to_front(hwnd);
            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            let _ = controller.SetBounds(client);
            let _ = controller.SetIsVisible(true);
            let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }

    /// Brings a window to the front. Started from a terminal, prestissimo is not the program in front,
    /// and Windows lets only that program hand the foreground on; with prestissimo's input attached to
    /// it for a moment, it is handed on.
    fn bring_to_front(hwnd: HWND) {
        // SAFETY: plain calls; the input queues are detached again right away.
        unsafe {
            if SetForegroundWindow(hwnd).as_bool() {
                return;
            }
            let theirs = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let ours = GetCurrentThreadId();
            if theirs != 0 && theirs != ours && AttachThreadInput(ours, theirs, true).as_bool() {
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                let _ = AttachThreadInput(ours, theirs, false);
            }
        }
    }

    extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let shared = current();
        let controller = || shared.as_ref().and_then(|s| s.controller_of(hwnd));
        // SAFETY: plain calls on this thread's windows and WebView2s; WM_DPICHANGED's lparam
        // points to a RECT.
        unsafe {
            match msg {
                WM_SIZE => {
                    if let Some(c) = controller() {
                        let mut client = RECT::default();
                        let _ = GetClientRect(hwnd, &mut client);
                        let _ = c.SetBounds(client);
                    }
                    LRESULT(0)
                }
                WM_MOVE => {
                    // Keeps the page's dropdowns and the like where they belong.
                    if let Some(c) = controller() {
                        let _ = c.NotifyParentWindowPositionChanged();
                    }
                    LRESULT(0)
                }
                WM_SETFOCUS => {
                    if let Some(c) = controller() {
                        let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
                    }
                    LRESULT(0)
                }
                WM_DPICHANGED => {
                    // Windows suggests where the window goes, at the new display's scale.
                    let r = *(lparam.0 as *const RECT);
                    let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                    LRESULT(0)
                }
                WM_CLOSE => {
                    if let Some(s) = &shared {
                        s.push(Ev::Close(hwnd));
                    }
                    LRESULT(0)
                }
                WM_KEYDOWN if wparam.0 == VK_ESCAPE as usize => {
                    if let Some(s) = &shared {
                        s.push(Ev::Close(s.main));
                    }
                    LRESULT(0)
                }
                WM_TIMER if wparam.0 == POLL_TIMER => {
                    if let Some(s) = &shared {
                        s.push(Ev::Poll);
                    }
                    LRESULT(0)
                }
                // Only wakes the loop, which takes the answer.
                WM_CHECKED => LRESULT(0),
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }

    /// The window that Ctrl+C in the terminal closes, while one is open.
    static CTRL_C_WINDOW: AtomicIsize = AtomicIsize::new(0);

    /// While it lives, Ctrl+C (or Ctrl+Break) in the terminal closes the sign-in window, which
    /// cancels the sign-in cleanly (its profile is deleted) instead of ending prestissimo on the spot.
    struct CtrlC;

    impl CtrlC {
        fn catch(window: HWND) -> CtrlC {
            CTRL_C_WINDOW.store(window.0 as isize, Ordering::Release);
            // SAFETY: registers a handler that only posts a message.
            let _ = unsafe { SetConsoleCtrlHandler(Some(on_ctrl_c), true) };
            CtrlC
        }
    }

    impl Drop for CtrlC {
        fn drop(&mut self) {
            // SAFETY: removes the handler registered above.
            let _ = unsafe { SetConsoleCtrlHandler(Some(on_ctrl_c), false) };
            CTRL_C_WINDOW.store(0, Ordering::Release);
        }
    }

    /// Runs on a thread of its own, so it only posts a message.
    unsafe extern "system" fn on_ctrl_c(kind: u32) -> BOOL {
        let window = CTRL_C_WINDOW.load(Ordering::Acquire);
        if window == 0 || (kind != CTRL_C_EVENT && kind != CTRL_BREAK_EVENT) {
            return BOOL(0);
        }
        // SAFETY: posting to a window that may be gone already is harmless.
        let posted = unsafe { PostMessageW(Some(HWND(window as *mut c_void)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        BOOL::from(posted.is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A token-like string (base64 alphabet, pseudo-random).
    fn fake_token(len: usize, seed: u64) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                ALPHABET[(x >> 58) as usize] as char
            })
            .collect()
    }

    const NOW: f64 = 1_797_033_600.0; // 2026-12-12

    fn cookie(name: &str, value: &str, domain: &str) -> Cookie {
        Cookie { name: name.into(), value: Secret::from(value.to_string()), domain: domain.into(), expires: NOW + 86_400.0, session: false }
    }

    fn picked(cookies: &[Cookie]) -> Option<String> {
        pick_token(cookies, "music.apple.com", NOW).map(|s| s.as_str().to_string())
    }

    // -- the token among the cookies -------------------------------------------------------------

    #[test]
    fn the_token_is_the_media_user_token_cookie_and_other_apple_cookies_are_ignored() {
        let token = fake_token(400, 1);
        let other = fake_token(400, 2);
        assert_eq!(picked(&[cookie("media-user-token", &token, "music.apple.com")]), Some(token.clone()));
        // Other Apple cookies, however token-like, are not it; nor are near names.
        let others = [
            cookie("itua", &other, ".apple.com"),
            cookie("myacinfo", &other, ".apple.com"),
            cookie("media-user-token-backup", &other, "music.apple.com"),
            cookie("Media-User-Token", &other, "music.apple.com"),
            cookie("media-user-tokens", &other, "music.apple.com"),
        ];
        assert_eq!(picked(&others), None);
        let mut all: Vec<Cookie> = others.into_iter().collect();
        all.push(cookie("media-user-token", &token, ".music.apple.com"));
        assert_eq!(picked(&all), Some(token));
    }

    #[test]
    fn host_only_and_domain_cookies_apply_as_a_browser_applies_them() {
        let token = fake_token(300, 3);
        for domain in ["music.apple.com", "MUSIC.Apple.com", ".music.apple.com", ".apple.com", ".APPLE.COM"] {
            assert_eq!(picked(&[cookie(TOKEN_COOKIE, &token, domain)]), Some(token.clone()), "{domain}");
        }
        // A host-only cookie of another host, even apple.com itself, is not sent to
        // music.apple.com; nor are look-alikes and other sites' cookies.
        for domain in [
            "apple.com",
            "beta.music.apple.com",
            ".beta.music.apple.com",
            "music.apple.com.evil.example",
            ".music.apple.com.evil.example",
            ".evilapple.com",
            "evil.example",
            ".com",
            ".",
            "",
        ] {
            assert_eq!(picked(&[cookie(TOKEN_COOKIE, &token, domain)]), None, "{domain}");
        }
        // Both kinds: the host-only cookie is the closer one.
        let (host_only, wide) = (fake_token(300, 4), fake_token(300, 5));
        let both = [cookie(TOKEN_COOKIE, &wide, ".apple.com"), cookie(TOKEN_COOKIE, &host_only, "music.apple.com")];
        assert_eq!(picked(&both), Some(host_only));
        let both = [cookie(TOKEN_COOKIE, &wide, ".apple.com"), cookie(TOKEN_COOKIE, &fake_token(300, 6), ".music.apple.com")];
        assert_eq!(picked(&both), Some(fake_token(300, 6)));
    }

    #[test]
    fn expired_cookies_are_ignored_and_session_cookies_are_taken() {
        let token = fake_token(300, 7);
        let mut c = cookie(TOKEN_COOKIE, &token, "music.apple.com");
        c.expires = NOW - 1.0;
        assert_eq!(picked(&[c]), None);
        let mut c = cookie(TOKEN_COOKIE, &token, "music.apple.com");
        c.expires = NOW;
        assert_eq!(picked(&[c]), None, "expires now: gone");
        let mut c = cookie(TOKEN_COOKIE, &token, "music.apple.com");
        (c.expires, c.session) = (-1.0, true);
        assert_eq!(picked(&[c]), Some(token.clone()));
        // An expired cookie next to a live one: the live one.
        let live = fake_token(300, 8);
        let mut old = cookie(TOKEN_COOKIE, &token, "music.apple.com");
        old.expires = NOW - 3600.0;
        assert_eq!(picked(&[old, cookie(TOKEN_COOKIE, &live, ".apple.com")]), Some(live));
    }

    #[test]
    fn empty_and_malformed_values_are_refused_by_the_token_check() {
        let t = fake_token(400, 9);
        for bad in [
            String::new(),
            "short".to_string(),
            t[..99].to_string(),
            format!("{} {}", &t[..200], &t[200..]),
            format!("{}é{}", &t[..200], &t[200..]),
            "x".repeat(9 * 1024),
        ] {
            assert_eq!(picked(&[cookie(TOKEN_COOKIE, &bad, "music.apple.com")]), None, "{} characters", bad.len());
        }
        // A refused value does not hide a good one of another kind.
        let both = [cookie(TOKEN_COOKIE, "short", "music.apple.com"), cookie(TOKEN_COOKIE, &t, ".apple.com")];
        assert_eq!(picked(&both), Some(t.clone()));
        // A quoted value is taken without its quotes, as a pasted one would be.
        assert_eq!(picked(&[cookie(TOKEN_COOKIE, &format!("\"{t}\""), "music.apple.com")]), Some(t));
    }

    // -- where the window may go -----------------------------------------------------------------

    #[test]
    fn only_apple_hosts_over_https_are_allowed_at_the_top_level() {
        let apple = AllowList::apple();
        for url in [
            "https://music.apple.com/",
            "https://music.apple.com/login",
            "https://music.apple.com/us/new?l=en-US#top",
            "https://music.apple.com",
            "https://music.apple.com:443/x",
            "HTTPS://MUSIC.APPLE.COM/",
            "https://apple.com/",
            "https://idmsa.apple.com/appleauth/auth/authorize/signin?frame_id=x",
            "https://appleid.apple.com/account",
            "https://authorize.music.apple.com/woa",
            "https://www.icloud.com/",
            "https://is1-ssl.mzstatic.com/image/thumb/x.jpg",
            "https://www.cdn-apple.com/x",
            "https://music.apple.com\\@evil.example/",
            "about:blank",
        ] {
            assert!(navigation_allowed(url, &apple), "{url}");
        }
        for url in [
            "http://music.apple.com/",
            "http://apple.com/",
            "https://music.apple.com.evil.example/",
            "https://apple.com.evil/",
            "https://evilapple.com/",
            "https://music-apple.com/",
            "https://apple.co/",
            "https://xn--pple-43d.com/",
            "https://music.apple.com./",
            "https://music.apple.com@evil.example/",
            "https://user:pass@music.apple.com/",
            "https://evil.example\\@music.apple.com/",
            "https://evil.example/?next=https://music.apple.com/",
            "https://evil.example/#music.apple.com",
            "https://evil.example/music.apple.com",
            "https://music.apple.com:8443/",
            "https://music.apple.com:/",
            "https://music.apple.com:99999/",
            "https://music.apple.com\t.evil.example/",
            "https://music%2eapple.com/",
            "https://[::1]/",
            "https://17.253.144.10/",
            "https:///music.apple.com",
            "https:music.apple.com",
            "//music.apple.com/",
            "ftp://music.apple.com/",
            "wss://music.apple.com/",
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///C:/Windows/win.ini",
            "about:srcdoc",
            "edge://settings",
            "",
        ] {
            assert!(!navigation_allowed(url, &apple), "{url}");
        }
    }

    #[test]
    fn the_test_allow_list_admits_its_local_origin_and_nothing_else() {
        let local = AllowList::local(8123);
        assert!(local.allows("http://127.0.0.1:8123/"));
        assert!(local.allows("http://127.0.0.1:8123/popup?x=1"));
        for url in [
            "http://127.0.0.1:8124/",
            "http://127.0.0.1/",
            "https://127.0.0.1:8123/",
            "http://localhost:8123/",
            "https://music.apple.com/",
            "http://127.0.0.1:8123@evil.example/",
        ] {
            assert!(!local.allows(url), "{url}");
        }
    }

    // -- when the window cannot open -------------------------------------------------------------

    #[test]
    fn without_the_webview2_runtime_the_paste_flow_takes_over_with_one_sentence_why() {
        assert_eq!(runtime_problem(Ok("148.0.3967.96".into())), None, "installed: the window opens");
        let missing = runtime_problem(Err(NO_RUNTIME_CODE)).expect("not installed: no window");
        assert_eq!(runtime_problem(Ok(String::new())), Some(missing.clone()), "no version is no runtime");
        assert_eq!(runtime_problem(Ok("  ".into())), Some(missing.clone()));
        assert!(missing.contains("WebView2") && missing.contains("asks for the token instead"), "{missing}");
        // One sentence: a single full stop, at the end.
        assert_eq!(missing.matches(". ").count(), 0, "{missing}");
        assert!(missing.ends_with('.'));
        let other = runtime_problem(Err(0x8000_4005_u32 as i32)).expect("a broken runtime: no window");
        assert!(other.contains("0x80004005") && other.contains("asks for the token instead"), "{other}");
    }

    // -- budget ----------------------------------------------------------------------------------

    #[test]
    fn budget_a_full_cookie_jar_and_a_2_mb_url_are_judged_in_under_50ms() {
        // Chromium keeps at most about 3,300 cookies. Worst case: every one is a 4 KB
        // media-user-token for music.apple.com that the token check reads to its end before it
        // refuses it (a space at the very end); the good one comes last.
        let token = fake_token(800, 10);
        let bad = format!("{} x", fake_token(4094, 11));
        let mut jar: Vec<Cookie> = (0..3_300).map(|i| cookie(TOKEN_COOKIE, &bad, if i % 2 == 0 { ".apple.com" } else { "music.apple.com" })).collect();
        jar.push(cookie(TOKEN_COOKIE, &token, ".music.apple.com"));
        // The longest URL Chromium takes: 2 MB.
        let long = format!("https://music.apple.com/?q={}", "a".repeat(2 * 1024 * 1024));
        let apple = AllowList::apple();
        let t = Instant::now();
        let got = pick_token(&jar, "music.apple.com", NOW);
        let allowed = navigation_allowed(&long, &apple);
        let took = t.elapsed();
        assert_eq!(got.map(|s| s.as_str().to_string()), Some(token));
        assert!(allowed);
        assert!(took < Duration::from_millis(50), "{took:?}");
    }

    // -- the real window -------------------------------------------------------------------------

    #[cfg(windows)]
    mod real_window {
        use super::super::*;
        use super::fake_token;
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};

        /// A local site standing in for music.apple.com. `/` sets a decoy token cookie that is too
        /// short and another cookie, tries a popup and a navigation outside the allow-list, and
        /// opens `/popup`, which tells its opener the sign-in is done and closes itself; then the
        /// page sets the real token cookie (no navigation, so only the once-a-second read finds it).
        struct TestSite {
            port: u16,
            paths: Arc<Mutex<Vec<String>>>,
        }

        impl TestSite {
            fn start(token: &str) -> TestSite {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                let paths = Arc::new(Mutex::new(Vec::new()));
                let (seen, token) = (paths.clone(), token.to_string());
                std::thread::spawn(move || {
                    for stream in listener.incoming().flatten() {
                        let (seen, token) = (seen.clone(), token.clone());
                        std::thread::spawn(move || serve(stream, port, &token, &seen));
                    }
                });
                TestSite { port, paths }
            }

            fn paths(&self) -> Vec<String> {
                self.paths.lock().unwrap().clone()
            }
        }

        fn serve(mut stream: TcpStream, port: u16, token: &str, seen: &Mutex<Vec<String>>) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => request.extend_from_slice(&chunk[..n]),
                }
                if request.len() > 64 * 1024 {
                    return;
                }
            }
            let path = String::from_utf8_lossy(&request).split_whitespace().nth(1).unwrap_or("").to_string();
            seen.lock().unwrap().push(path.clone());
            let main_page = format!(
                "<!doctype html><title>Test sign-in</title><p>Test sign-in page</p><script>\n\
                 window.addEventListener('message', function (e) {{\n\
                   if (e.data === 'signed-in') document.cookie = 'media-user-token={token}; path=/';\n\
                 }});\n\
                 window.open('http://localhost:{port}/blocked-popup');\n\
                 window.open('/popup', 'signin', 'width=420,height=560');\n\
                 setTimeout(function () {{ location.href = 'http://localhost:{port}/blocked-navigation'; }}, 200);\n\
                 </script>"
            );
            let popup = "<!doctype html><title>Popup</title><p>Signing in</p><script>\n\
                         window.opener.postMessage('signed-in', '*');\n\
                         setTimeout(function () { window.close(); }, 300);\n\
                         </script>";
            let (status, cookies, body) = match path.as_str() {
                "/" => ("200 OK", "Set-Cookie: media-user-token=short; Path=/\r\nSet-Cookie: itua=not-the-token; Path=/\r\n", main_page),
                "/popup" => ("200 OK", "", popup.to_string()),
                _ => ("404 Not Found", "", String::new()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{cookies}Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }

        fn sign_in_window() -> Option<windows::Win32::Foundation::HWND> {
            // SAFETY: a plain lookup by class name.
            unsafe { FindWindowW(window::CLASS, PCWSTR::null()) }.ok().filter(|h| !h.is_invalid())
        }

        #[test]
        #[ignore = "opens a real sign-in window (WebView2) on a local test page"]
        fn the_sign_in_window_picks_up_the_token_hands_it_on_and_closes_by_itself() {
            const BUDGET: Duration = Duration::from_secs(15);
            let token = fake_token(600, 42);
            let site = TestSite::start(&token);
            let dir = std::env::temp_dir().join(format!("prestissimo-login-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let token_file = dir.join("user-token.txt");
            let start = format!("http://127.0.0.1:{}/", site.port);
            let cfg = Config {
                start_url: start.clone(),
                cookie_url: start,
                cookie_host: "127.0.0.1".into(),
                allow: AllowList::local(site.port),
                user_data: dir.join("login-webview"),
            };
            let asked = Arc::new(Mutex::new(Vec::<String>::new()));
            let check: Validator = {
                let asked = asked.clone();
                Arc::new(move |t: &str| {
                    asked.lock().unwrap().push(t.to_string());
                    Ok(TokenStatus::Valid { storefront: "zz".into() })
                })
            };
            let mut saved = Vec::new();
            let mut save = |t: &str| -> Result<()> {
                saved.push(t.to_string());
                crate::setup::save_token(&token_file, t)
            };
            // Should the window stay open, it is closed (a cancel), so the test fails instead of
            // hanging.
            let (done, watchdog) = mpsc::channel::<()>();
            let guard = std::thread::spawn(move || {
                if watchdog.recv_timeout(BUDGET + Duration::from_secs(10)).is_err() {
                    if let Some(h) = sign_in_window() {
                        // SAFETY: posting to a window of this process.
                        let _ = unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                    }
                }
            });
            let mut out = Vec::new();
            let t = Instant::now();
            let outcome = sign_in(&cfg, Some(check), &mut save, &mut out).unwrap();
            let took = t.elapsed();
            let _ = done.send(());
            guard.join().unwrap();
            eprintln!("sign-in window: opened, picked up the token, checked, saved and closed in {took:?}");

            assert!(matches!(&outcome, Outcome::Saved { storefront: Some(s) } if s == "zz"), "{outcome:?}, paths {:?}", site.paths());
            assert!(took < BUDGET, "took {took:?}");
            assert!(sign_in_window().is_none(), "the window is gone");
            // The decoy (too short) never reached the validator; the token did, once.
            assert_eq!(*asked.lock().unwrap(), [token.clone()]);
            assert_eq!(saved, [token.clone()]);
            assert_eq!(std::fs::read_to_string(&token_file).unwrap(), token);
            let paths = site.paths();
            assert!(paths.iter().any(|p| p == "/popup"), "the popup opened: {paths:?}");
            assert!(!paths.iter().any(|p| p.contains("blocked")), "nothing outside the allow-list loaded: {paths:?}");
            assert!(!cfg.user_data.exists(), "the window's profile (with its cookies) is deleted");
            let out = String::from_utf8(out).unwrap();
            assert!(!out.contains(&token[..40]), "{out}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
