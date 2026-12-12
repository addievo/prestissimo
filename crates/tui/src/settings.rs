//! Settings (SETTINGS track): the web app's settings, in the terminal and a little better. `,`
//! opens it from anywhere (Alt+, while typing a search), and so does the sidebar's last row. Up
//! and Down pick an item, Enter or Space runs or toggles it, Left and Right change an option, Esc
//! goes back. `?` (Alt+? while typing) shows every key in a scrollable overlay, from anywhere.
//!
//! Its sections, top to bottom: Account (signed in or not, the storefront, Sign in again, Sign out
//! after a question), Playback (Autoplay, the warm-up at start, lyrics open at start, Hide
//! explicit songs, the sound output: Windows' own per-app output setting and its sound settings),
//! Library (when it last synced, how many songs, Sync now, Auto sync every), AI assistants (each
//! client `prestissimo connect` knows, connected or not, and Enter connects or disconnects it),
//! Interface (the sidebar, the screen Prestissimo opens on) and About and help (the version, the
//! update check, the update command, the keys, the README).
//!
//! The choices are saved with the rest of the state ([`Saved`]). Whatever is slow or leaves the
//! app (the account, the AI clients' configs and programs, GitHub, the clipboard, Windows'
//! settings, the browser) runs on the settings worker ([`start`]): a channel send, never a wait;
//! its answers come back through the inbox as [`Update::Settings`]. The library's auto sync is a
//! timer thread ([`start_auto_sync`]) that sleeps until the next sync is due and then asks for the
//! same resync as Sync now; nothing polls.
//!
//! This module is a child of crate::app (declared there), so its `impl App` block reaches the
//! app's state the way app.rs itself does; crate::ui's settings_ui draws it.

use super::{App, Cursor, Hold, Nav, PlayState};
use crate::catalog::Catalog;
use crate::engine::EngineLink;
use crate::inbox::{Notifier, Update};
use crate::setup::ai_clients::{Assistant, Status, WEB_COMMAND};
use crate::state::{AutoSync, OpenOn, Saved};
use crossterm::event::KeyCode;
use prestissimo_apple::browse::{Item as PageItem, Page};
use prestissimo_apple::Song;
use prestissimo_protocol::Command;
use serde_json::Value;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// This build's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Where the update check asks (one GET, only when the user picks it or reaches About).
pub const RELEASES_URL: &str = "https://api.github.com/repos/addievo/prestissimo/releases/latest";
/// The README's one-line install, which also updates.
pub const UPDATE_COMMAND: &str = "irm https://github.com/addievo/prestissimo/releases/latest/download/install.ps1 | iex";
/// Help: the README on GitHub.
pub const HELP_URL: &str = "https://github.com/addievo/prestissimo#readme";
/// Windows' per-app sound output and volume.
pub const APP_VOLUME_SETTINGS: &str = "ms-settings:apps-volume";
/// Windows' sound settings.
pub const SOUND_SETTINGS: &str = "ms-settings:sound";
/// The AI assistants are asked about again when Settings opens, at most this often.
pub const ASSISTANTS_FRESH: Duration = Duration::from_secs(30);
/// A sync asked for here counts as under way for at most this long: one that failed (offline)
/// says so on the status line and must not hold Sync now back for good.
pub const SYNC_PATIENCE: Duration = Duration::from_secs(10 * 60);
/// What the help bar says while Settings is open.
pub const HINT: &str = "↑↓ choose  enter change  ←/→ option  esc back  ? keys  q quit";

// ---------------------------------------------------------------------------------------------
// The page: sections and items
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Account,
    Playback,
    Library,
    Assistants,
    Interface,
    About,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Section::Account => "Account",
            Section::Playback => "Playback",
            Section::Library => "Library",
            Section::Assistants => "AI assistants",
            Section::Interface => "Interface",
            Section::About => "About and help",
        }
    }
}

/// One item of the page. Some only say something (the account's state, the storefront, the
/// output, the library's figures, the version): the cursor steps over them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    SignedIn,
    Storefront,
    SignInAgain,
    SignOut,
    Autoplay,
    WarmUp,
    Lyrics,
    HideExplicit,
    SoundOutput,
    ChooseOutput,
    SoundSettings,
    LastSynced,
    SongCount,
    SyncNow,
    AutoSync,
    Assistant(Assistant),
    Sidebar,
    OpenOn,
    Version,
    CheckUpdates,
    CopyUpdateCommand,
    Keys,
    Help,
}

impl Item {
    pub fn label(self) -> &'static str {
        match self {
            Item::SignedIn => "Apple Music",
            Item::Storefront => "Storefront",
            Item::SignInAgain => "Sign in again",
            Item::SignOut => "Sign out",
            Item::Autoplay => "Autoplay",
            Item::WarmUp => "Warm up playback at start",
            Item::Lyrics => "Lyrics open at start",
            Item::HideExplicit => "Hide explicit songs",
            Item::SoundOutput => "Sound output",
            Item::ChooseOutput => "Choose the output for Prestissimo",
            Item::SoundSettings => "Sound settings",
            Item::LastSynced => "Last synced",
            Item::SongCount => "Songs",
            Item::SyncNow => "Sync now",
            Item::AutoSync => "Auto sync every",
            Item::Assistant(a) => a.name(),
            Item::Sidebar => "Sidebar",
            Item::OpenOn => "Open on",
            Item::Version => "Version",
            Item::CheckUpdates => "Check for updates",
            Item::CopyUpdateCommand => "Copy the update command",
            Item::Keys => "Keys",
            Item::Help => "Help",
        }
    }

    /// Whether the cursor stops on it (it does something).
    pub fn selectable(self) -> bool {
        !matches!(self, Item::SignedIn | Item::Storefront | Item::SoundOutput | Item::LastSynced | Item::SongCount | Item::Version)
    }

    /// What it does, for the line under the page (some say more as things stand: see
    /// [`App::settings_about`]).
    pub fn about(self) -> &'static str {
        match self {
            Item::SignedIn | Item::Storefront => "Your Apple Music account on this PC",
            Item::SignInAgain => "Opens Apple's own sign-in window, as at the first start",
            Item::SignOut => "Deletes the saved sign-in and the sign-in window's data; playback stops (asked first)",
            Item::Autoplay => "When the queue ends, similar songs follow it (also o)",
            Item::WarmUp => "Prepares Windows' protected playback as Prestissimo starts, so the first song starts at once",
            Item::Lyrics => "Opens the lyrics pane when Prestissimo starts (l shows or hides it any time)",
            Item::HideExplicit => "Leaves explicit songs out of search results, pages, Autoplay and stations",
            Item::SoundOutput => "Prestissimo plays through Windows' default output unless Windows is told otherwise",
            Item::ChooseOutput => "Opens Windows' app volume settings: pick an output for prestissimo-engine while a song plays",
            Item::SoundSettings => "Opens Windows' sound settings",
            Item::LastSynced | Item::SongCount => "Your library is a copy kept on this PC, so lists and search never wait",
            Item::SyncNow => "Brings the copy of your library up to date with Apple Music now",
            Item::AutoSync => "Syncs your library again while Prestissimo runs",
            Item::Assistant(_) => "Lets the AI client play, search and queue music in Prestissimo",
            Item::Sidebar => "The sidebar on the left of a window at least 100 columns wide (also b)",
            Item::OpenOn => "The screen Prestissimo starts on",
            Item::Version => "The version of Prestissimo running",
            Item::CheckUpdates => "Asks GitHub for the latest release",
            Item::CopyUpdateCommand => "Puts the one-line update on the clipboard: paste it into PowerShell",
            Item::Keys => "Every key, also with ? from anywhere",
            Item::Help => "Opens Prestissimo's README in your browser",
        }
    }
}

/// A line of the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Header(Section),
    Item(Item),
    Gap,
}

/// The page, top to bottom.
pub const ROWS: &[Row] = &[
    Row::Header(Section::Account),
    Row::Item(Item::SignedIn),
    Row::Item(Item::Storefront),
    Row::Item(Item::SignInAgain),
    Row::Item(Item::SignOut),
    Row::Gap,
    Row::Header(Section::Playback),
    Row::Item(Item::Autoplay),
    Row::Item(Item::WarmUp),
    Row::Item(Item::Lyrics),
    Row::Item(Item::HideExplicit),
    Row::Item(Item::SoundOutput),
    Row::Item(Item::ChooseOutput),
    Row::Item(Item::SoundSettings),
    Row::Gap,
    Row::Header(Section::Library),
    Row::Item(Item::LastSynced),
    Row::Item(Item::SongCount),
    Row::Item(Item::SyncNow),
    Row::Item(Item::AutoSync),
    Row::Gap,
    Row::Header(Section::Assistants),
    Row::Item(Item::Assistant(Assistant::ClaudeCode)),
    Row::Item(Item::Assistant(Assistant::Codex)),
    Row::Item(Item::Assistant(Assistant::ClaudeDesktop)),
    Row::Item(Item::Assistant(Assistant::ClaudeWeb)),
    Row::Gap,
    Row::Header(Section::Interface),
    Row::Item(Item::Sidebar),
    Row::Item(Item::OpenOn),
    Row::Gap,
    Row::Header(Section::About),
    Row::Item(Item::Version),
    Row::Item(Item::CheckUpdates),
    Row::Item(Item::CopyUpdateCommand),
    Row::Item(Item::Keys),
    Row::Item(Item::Help),
];

fn selectable(i: usize) -> bool {
    matches!(ROWS.get(i), Some(Row::Item(item)) if item.selectable())
}

/// The row of an item.
pub fn row_of(item: Item) -> usize {
    ROWS.iter().position(|r| *r == Row::Item(item)).unwrap_or(0)
}

/// The section row `i` is in.
pub fn section_of(i: usize) -> Option<Section> {
    ROWS.get(..=i)?.iter().rev().find_map(|r| match r {
        Row::Header(s) => Some(*s),
        _ => None,
    })
}

/// Every key, for the keys overlay: a heading (an empty key) and the keys under it.
pub const KEYS: &[(&str, &str)] = &[
    ("", "Anywhere"),
    ("1 to 9", "Home, New, Radio, Search, Songs, Albums, Artists, Playlists, Queue"),
    ("Alt+1 to Alt+9", "the same, also while typing a search"),
    ("/", "search your library and Apple Music"),
    ("Space", "pause or play"),
    ("n  p", "next and previous song"),
    ("Left  Right", "seek 5 seconds (along a shelf on a page)"),
    ("+  -", "volume"),
    ("m", "mute and unmute"),
    ("s", "shuffle the queue"),
    ("r", "repeat: off, all, one"),
    ("o", "Autoplay on or off"),
    ("l", "lyrics"),
    (".", "actions for what is under the cursor, or the playing song"),
    (",", "Settings (Alt+, while typing)"),
    ("?", "these keys (Alt+? while typing)"),
    ("b", "the sidebar on or off"),
    ("Tab", "between the sidebar and the list"),
    ("q  Ctrl+C", "quit"),
    ("", "Lists"),
    ("Up  Down  j  k", "move"),
    ("PageUp  PageDown", "a screen at a time"),
    ("Home  End  g  G", "to the top or the bottom"),
    ("Enter", "play a song, open an album, playlist or artist"),
    ("Esc  Backspace  h", "back"),
    ("a  A", "add to the queue: last, or next"),
    ("P  S", "play or shuffle all of an opened album or playlist"),
    ("x  Delete", "remove from the queue (in the Queue)"),
    ("", "Pages: Home, New, Radio, artists, albums"),
    ("Up  Down", "between shelves"),
    ("Left  Right", "along a shelf"),
    ("Enter", "play a song (its shelf follows), open an item, play a station"),
    ("P  S", "on an artist's page: play or shuffle their top songs"),
    ("F", "on an artist's page: favourite them (again: remove them)"),
    ("r", "try again, on a page that could not load"),
    ("", "Search"),
    ("Enter", "play or open the row (from the box: and leave the box)"),
    ("r", "try again, when the browse categories could not load"),
    ("", "The search box"),
    ("Esc  Tab  Shift+Tab", "leave the box for the results (a pasted Tab stays a space)"),
    ("Left  Right  Home  End", "move in the query"),
    ("Ctrl+U  Ctrl+W", "clear the query, delete a word"),
    ("", "Menus and questions"),
    ("Up  Down  Enter", "choose"),
    ("Esc", "close"),
    ("y", "yes, where a menu asks first (delete, sign out)"),
    ("", "Settings"),
    ("Up  Down", "pick an item"),
    ("Enter  Space", "run it, or turn it on or off"),
    ("Left  Right", "change an option"),
    ("Esc", "back"),
    ("", "Media keys and the Windows media overlay"),
    ("Play/Pause  Next  Previous  Stop", "work too, also while a game has focus"),
];

// ---------------------------------------------------------------------------------------------
// The state
// ---------------------------------------------------------------------------------------------

/// The account, as the worker last found it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Account {
    /// Not asked (nothing to ask with here, or Settings has not opened yet).
    #[default]
    Unknown,
    Checking,
    SignedOut,
    /// Signed in: the storefront's code and name, or why they could not be read.
    SignedIn { storefront: Result<(String, String), String> },
}

/// Where an AI assistant stands, as Settings knows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Link {
    #[default]
    Unknown,
    Checking,
    /// Connecting or disconnecting: what it says meanwhile.
    Working(&'static str),
    Known(Status),
}

/// The update check's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheck {
    /// A newer release is out: its version.
    Newer(String),
    Same,
    /// This build is newer than the latest release (a build from source): the release's version.
    Older(String),
    /// No release is published.
    NoRelease,
    /// Why it could not be told.
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Check {
    #[default]
    NotChecked,
    Checking,
    Done(UpdateCheck),
}

/// The library as Settings shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LibraryInfo {
    /// "YYYY-MM-DDTHH:MM:SSZ".
    pub last_synced: Option<String>,
    pub songs: Option<usize>,
    /// A sync asked for here has not finished.
    pub syncing: bool,
}

/// A question waiting for `y`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    SignOut,
    /// Unlinking claude.ai signs out every AI client connected through the relay.
    Unlink(Assistant),
}

/// When the library's auto sync is due: what the timer thread ([`start_auto_sync`]) is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    /// The last sync (or the start of one under way), seconds since the epoch; None: never.
    pub last: Option<u64>,
    pub every: AutoSync,
}

/// The settings the app holds.
#[derive(Default)]
pub struct Settings {
    /// The page is on screen (over the view, which stays where it was).
    pub open: bool,
    /// Its selected row (an index into [`ROWS`]) and first row shown.
    pub cursor: Cursor,
    /// The keys overlay, while open: its first line shown.
    pub keys: Option<usize>,
    pub confirm: Option<Confirm>,
    pub lyrics: bool,
    pub hide_explicit: bool,
    pub warm_up: bool,
    pub auto_sync: AutoSync,
    pub open_on: OpenOn,
    pub account: Account,
    /// Per assistant, in [`Assistant::ALL`]'s order.
    pub assistants: [Link; 4],
    pub update: Check,
    pub library: LibraryInfo,
    /// The worker ([`start`]); None in the demo, headless and most tests.
    worker: Option<Box<dyn FnMut(Request)>>,
    /// Sync now: the same resync an action that changed the library asks for (false when it
    /// could not be asked for).
    sync: Option<Box<dyn FnMut() -> bool>>,
    /// Tells the auto sync timer when the next sync is due.
    schedule: Option<Box<dyn FnMut(Schedule)>>,
    /// When the last sync asked for (at launch, by Sync now) started: the timer counts from it
    /// until the sync's own time is known.
    sync_started: Option<u64>,
    assistants_asked: Option<Instant>,
    /// The user asked for the update check (its answer goes to the status line too).
    update_asked: bool,
}

impl Settings {
    pub fn new(saved: &Saved) -> Self {
        let first = (0..ROWS.len()).find(|&i| selectable(i)).unwrap_or(0);
        Settings {
            cursor: Cursor { selected: first, top: 0 },
            lyrics: saved.lyrics,
            hide_explicit: saved.hide_explicit,
            warm_up: saved.warm_up,
            auto_sync: saved.auto_sync,
            open_on: saved.open_on,
            ..Settings::default()
        }
    }

    fn link(&self, a: Assistant) -> &Link {
        &self.assistants[index(a)]
    }
}

fn index(a: Assistant) -> usize {
    Assistant::ALL.iter().position(|x| *x == a).unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Pure helpers: values, times, versions
// ---------------------------------------------------------------------------------------------

/// How a value shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    On,
    Off,
    /// An option Left and Right change.
    Choice,
    Plain,
    Muted,
    Good,
    Warn,
    /// Runs something: no value, Enter does it.
    Action,
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Seconds since the epoch for "YYYY-MM-DDTHH:MM:SS..." (UTC); None when malformed.
pub fn iso8601_to_unix(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
}

/// "just now", "1 minute ago", "3 hours ago", "2 days ago".
pub fn ago(secs: u64) -> String {
    let (n, unit) = match secs {
        0..60 => return "just now".into(),
        60..3600 => (secs / 60, "minute"),
        3600..86_400 => (secs / 3600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

/// "in about 3 hours", "within a minute".
pub fn within(d: Duration) -> String {
    let s = d.as_secs();
    let (n, unit) = match s {
        0..60 => return "within a minute".into(),
        60..3600 => (s.div_ceil(60), "minute"),
        3600..86_400 => ((s + 1800) / 3600, "hour"),
        _ => ((s + 43_200) / 86_400, "day"),
    };
    format!("in about {n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// What the library's last sync shows: "2026-12-13 03:12 UTC (2 hours ago)", or "Never".
pub fn synced_text(last: Option<&str>, now: u64) -> String {
    let Some((at, t)) = last.and_then(|s| Some((s, iso8601_to_unix(s)?))) else { return "Never".into() };
    format!("{} UTC ({})", at.get(..16).unwrap_or(at).replace('T', " "), ago(now.saturating_sub(t)))
}

/// 12345 as "12,345".
pub fn grouped(n: usize) -> String {
    let d = n.to_string();
    let mut s = String::with_capacity(d.len() + d.len() / 3);
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i) % 3 == 0 {
            s.push(',');
        }
        s.push(c);
    }
    s
}

/// How long until the next auto sync: None when it is off; zero when one is due (or the library
/// never synced). Counted from the last sync; a clock that went back never puts it off by more
/// than one interval.
pub fn due_in(last: Option<u64>, every: AutoSync, now: u64) -> Option<Duration> {
    let every = every.every()?.as_secs();
    let Some(last) = last else { return Some(Duration::ZERO) };
    let due = last.saturating_add(every);
    Some(Duration::from_secs(due.saturating_sub(now).min(every)))
}

/// A release version: major, minor, patch, and whether it is a release (a pre-release such as
/// 0.3.0-beta sorts before 0.3.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64, bool);

impl Version {
    /// "v0.3.0", "0.3", "0.3.0-beta.1"; None for anything else.
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let (core, pre) = match s.find(['-', '+']) {
            Some(i) => (&s[..i], s[i..].starts_with('-')),
            None => (s, false),
        };
        let mut parts = core.split('.');
        let mut next = |required: bool| -> Option<u64> {
            match parts.next() {
                Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => p.parse().ok(),
                None if !required => Some(0),
                _ => None,
            }
        };
        let v = Version(next(true)?, next(false)?, next(false)?, !pre);
        parts.next().is_none().then_some(v)
    }
}

/// What GitHub's answer to [`RELEASES_URL`] means for this build (`current`).
pub fn update_verdict(status: u16, body: &str, current: &str) -> UpdateCheck {
    match status {
        200 => {}
        404 => return UpdateCheck::NoRelease,
        403 | 429 => return UpdateCheck::Failed("GitHub is limiting requests: try again later".into()),
        s => return UpdateCheck::Failed(format!("GitHub answered HTTP {s}")),
    }
    let Ok(json) = serde_json::from_str::<Value>(body) else { return UpdateCheck::Failed("GitHub's answer could not be read".into()) };
    let Some(tag) = json.get("tag_name").and_then(Value::as_str) else {
        return UpdateCheck::Failed("GitHub's answer names no version".into());
    };
    let shown = tag.trim().trim_start_matches(['v', 'V']).to_string();
    let (Some(latest), Some(mine)) = (Version::parse(tag), Version::parse(current)) else {
        return UpdateCheck::Failed(format!("the latest release's version ({}) could not be read", shown.chars().take(20).collect::<String>()));
    };
    match latest.cmp(&mine) {
        std::cmp::Ordering::Greater => UpdateCheck::Newer(shown),
        std::cmp::Ordering::Equal => UpdateCheck::Same,
        std::cmp::Ordering::Less => UpdateCheck::Older(shown),
    }
}

/// A short reason from an Apple Music failure: a refused sign-in says so.
fn reason(e: &anyhow::Error) -> String {
    let text = format!("{e:#}");
    if text.contains("HTTP 401") || text.contains("HTTP 403") {
        return "Apple refused the sign-in: sign in again".into();
    }
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 80 {
        format!("{}...", line.chars().take(77).collect::<String>())
    } else {
        line.to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// The app's side
// ---------------------------------------------------------------------------------------------

impl<C: Catalog, E: EngineLink> App<C, E> {
    // ---- wiring ----

    /// Where Settings' slow work goes: the worker ([`start`]) runs it off this thread and answers
    /// through the inbox. Without it, the account, the AI assistants and the update check say
    /// they are not available here.
    pub fn set_settings_worker(&mut self, ask: impl FnMut(Request) + 'static) {
        self.settings.worker = Some(Box::new(ask));
    }

    /// Sync now's resync (`sync`, the path an action that changed the library uses; false when
    /// the sync could not be asked for) and the auto sync timer (`schedule`, [`start_auto_sync`]),
    /// told at once when the next sync is due. `syncing_now`: a sync started at launch, which the
    /// timer counts from.
    pub fn set_settings_sync(&mut self, sync: impl FnMut() -> bool + 'static, schedule: impl FnMut(Schedule) + 'static, syncing_now: bool) {
        self.settings.sync = Some(Box::new(sync));
        self.settings.schedule = Some(Box::new(schedule));
        if syncing_now {
            self.settings.sync_started = Some(now_unix());
        }
        self.refresh_library_info();
        self.reschedule();
    }

    // ---- what the screen reads ----

    /// Whether Settings is on screen.
    pub fn settings_open(&self) -> bool {
        self.settings.open
    }

    /// Whether the keys overlay is open.
    pub fn keys_open(&self) -> bool {
        self.settings.keys.is_some()
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// What an item shows, and how.
    pub fn settings_value(&self, item: Item) -> (String, Tone) {
        let s = &self.settings;
        let flag = |on: bool| if on { ("On".to_string(), Tone::On) } else { ("Off".to_string(), Tone::Off) };
        let text = |t: &str, tone| (t.to_string(), tone);
        let worker = s.worker.is_some();
        match item {
            Item::SignedIn => match &s.account {
                Account::Unknown if !worker => text("Not known here", Tone::Muted),
                Account::Unknown | Account::Checking => text("Checking...", Tone::Muted),
                Account::SignedOut => text("Not signed in", Tone::Warn),
                Account::SignedIn { .. } => text("Signed in", Tone::Good),
            },
            Item::Storefront => match &s.account {
                Account::SignedIn { storefront: Ok((code, name)) } if name.is_empty() => (code.to_uppercase(), Tone::Plain),
                Account::SignedIn { storefront: Ok((code, name)) } => (format!("{} · {name}", code.to_uppercase()), Tone::Plain),
                Account::SignedIn { storefront: Err(why) } => (why.clone(), Tone::Warn),
                Account::Checking | Account::Unknown if worker => text("Checking...", Tone::Muted),
                _ => text("Not known", Tone::Muted),
            },
            Item::SignInAgain if self.sign_in_open => text("Apple's sign-in window is open", Tone::Muted),
            Item::Autoplay => flag(self.autoplay),
            Item::WarmUp => flag(s.warm_up),
            Item::Lyrics => flag(s.lyrics),
            Item::HideExplicit => flag(s.hide_explicit),
            Item::SoundOutput if self.player.no_output => text("No output is active: connect speakers or headphones", Tone::Warn),
            Item::SoundOutput => text("Windows default output", Tone::Plain),
            Item::LastSynced if self.sync_under_way() => text("Syncing now...", Tone::Muted),
            Item::LastSynced => (synced_text(s.library.last_synced.as_deref(), now_unix()), Tone::Plain),
            Item::SongCount => s.library.songs.map_or_else(|| text("Not known", Tone::Muted), |n| (grouped(n), Tone::Plain)),
            Item::SyncNow if self.sync_under_way() => text("Syncing...", Tone::Muted),
            Item::AutoSync => text(s.auto_sync.label(), Tone::Choice),
            Item::Assistant(a) => match s.link(a) {
                Link::Unknown if !worker => text("Not known here", Tone::Muted),
                Link::Unknown | Link::Checking => text("Checking...", Tone::Muted),
                Link::Working(w) => text(w, Tone::Muted),
                Link::Known(Status::Connected) => text("Connected", Tone::Good),
                Link::Known(Status::OtherCopy(_)) => text("Connected to another copy", Tone::Warn),
                Link::Known(Status::NotConnected) => text("Not connected", Tone::Plain),
                Link::Known(Status::NotFound(_)) => text("Not installed", Tone::Muted),
                Link::Known(Status::Unknown(_)) => text("Cannot tell", Tone::Warn),
            },
            Item::Sidebar => flag(self.sidebar.on),
            Item::OpenOn => text(s.open_on.label(), Tone::Choice),
            Item::Version => text(VERSION, Tone::Plain),
            Item::CheckUpdates => match &s.update {
                Check::NotChecked => text("", Tone::Action),
                Check::Checking => text("Checking...", Tone::Muted),
                Check::Done(UpdateCheck::Same) => text("Up to date", Tone::Good),
                Check::Done(UpdateCheck::Newer(v)) => (format!("Version {v} is out"), Tone::Warn),
                Check::Done(UpdateCheck::Older(_)) => text("Up to date (newer than the latest release)", Tone::Good),
                Check::Done(UpdateCheck::NoRelease) => text("No release is published yet", Tone::Muted),
                Check::Done(UpdateCheck::Failed(_)) => text("Could not check", Tone::Warn),
            },
            _ => text("", Tone::Action),
        }
    }

    /// The line under the page: what the selected item does, or more on where it stands.
    pub fn settings_about(&self) -> String {
        let s = &self.settings;
        let Some(Row::Item(item)) = ROWS.get(s.cursor.selected).copied() else { return String::new() };
        match item {
            Item::Assistant(a) => match (a, s.link(a)) {
                (Assistant::ClaudeWeb, Link::Known(Status::Connected)) => {
                    "Enter unlinks this PC: every AI client connected through your relay is signed out (asked first)".into()
                }
                (Assistant::ClaudeWeb, _) => format!("Set up in a terminal: enter copies `{WEB_COMMAND}` (it puts your own relay on Cloudflare)"),
                (_, Link::Known(Status::Connected)) => format!("Enter disconnects {}", a.name()),
                (_, Link::Known(Status::OtherCopy(path))) => format!("It runs {path}: enter connects this copy instead"),
                (_, Link::Known(Status::NotFound(what))) => format!("Not installed ({what}); enter prepares it anyway"),
                (_, Link::Known(Status::Unknown(why))) => why.clone(),
                _ => format!("Enter connects {}: {}", a.name(), item.about().to_lowercase().replace("lets the ai client", "it can then")),
            },
            Item::CheckUpdates => match &s.update {
                Check::Done(UpdateCheck::Failed(why)) => format!("Could not check: {why}"),
                Check::Done(UpdateCheck::Newer(v)) => format!("Version {v} is out: copy the update command and run it in PowerShell"),
                Check::Done(UpdateCheck::Older(v)) => format!("The latest release is {v}; this build is newer"),
                _ => item.about().into(),
            },
            Item::AutoSync => {
                let last = self.last_sync_for_schedule();
                match due_in(last, s.auto_sync, now_unix()) {
                    Some(_) if self.sync_under_way() => format!("{}; a sync is under way", item.about()),
                    Some(d) => format!("{}; the next sync is due {}", item.about(), within(d)),
                    None => item.about().into(),
                }
            }
            _ => item.about().into(),
        }
    }

    // ---- opening and closing ----

    /// Opens Settings over the view (`,`, or the sidebar's Settings). The account and the AI
    /// assistants are asked about (the account once, the assistants at most every
    /// [`ASSISTANTS_FRESH`]), and the library's figures read again.
    pub(crate) fn open_settings(&mut self) {
        let s = &mut self.settings;
        s.open = true;
        s.keys = None;
        if !selectable(s.cursor.selected) {
            s.cursor.selected = (0..ROWS.len()).find(|&i| selectable(i)).unwrap_or(0);
        }
        self.search.focused = false;
        self.sidebar.focused = false;
        let rows = self.sidebar_rows();
        let at = self.sidebar.settings_row();
        self.sidebar.point_at(at, rows);
        self.fit_settings();
        self.refresh_library_info();
        if self.settings.account == Account::Unknown {
            self.ask_account();
        }
        self.ask_assistants(false);
        self.maybe_check_about();
        self.dirty = true;
    }

    /// Back to the view (Esc, `,`, or another place chosen).
    fn close_settings(&mut self) {
        self.settings.open = false;
        self.settings.confirm = None;
        self.dirty = true;
        // The sidebar's cursor goes back to the view, unless the user is choosing in it, and the
        // view's page is brought up to date (Hide explicit songs may have changed).
        if !self.sidebar.focused {
            self.show_root(self.view);
        }
    }

    // ---- keys ----

    /// Settings' keys, after an open actions menu's and before everything else: the keys overlay
    /// and Settings' question take every key; `,` and `?` work from anywhere (with Alt while
    /// typing a search); while Settings is open its keys move and change it, and the keys that
    /// would act on the view under it do nothing. False when the key is someone else's (a digit
    /// or `/` closes Settings first).
    pub(crate) fn settings_key(&mut self, code: KeyCode, ctrl: bool, alt: bool) -> bool {
        if let Some(scroll) = self.settings.keys {
            self.dirty = true;
            let max = KEYS.len().saturating_sub(self.rows.max(1));
            let page = self.rows.max(1);
            self.settings.keys = match code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Backspace | KeyCode::Char('?' | 'q') => None,
                KeyCode::Char(',') => {
                    self.settings.keys = None;
                    self.open_settings();
                    return true;
                }
                KeyCode::Up | KeyCode::Char('k') => Some(scroll.saturating_sub(1)),
                KeyCode::Down | KeyCode::Char('j') => Some((scroll + 1).min(max)),
                KeyCode::PageUp => Some(scroll.saturating_sub(page)),
                KeyCode::PageDown | KeyCode::Char(' ') => Some((scroll + page).min(max)),
                KeyCode::Home | KeyCode::Char('g') => Some(0),
                KeyCode::End | KeyCode::Char('G') => Some(max),
                _ => Some(scroll),
            };
            return true;
        }
        if let Some(question) = self.settings.confirm {
            self.dirty = true;
            match code {
                // Only `y`: Enter chose the item, so a held Enter must never answer this too.
                KeyCode::Char('y' | 'Y') if !ctrl && !alt => {
                    self.settings.confirm = None;
                    match question {
                        Confirm::SignOut => {
                            if self.ask_settings_worker(Request::SignOut) {
                                self.status = Some("Signing out...".into());
                            }
                        }
                        Confirm::Unlink(a) => self.change_assistant(a, false),
                    }
                }
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('n' | 'N') => self.settings.confirm = None,
                _ => {}
            }
            return true;
        }
        let typing = self.search_focused();
        // `,` and `?`: plain (or AltGr) unless typing, Alt anywhere.
        let anywhere = (alt && !ctrl) || (ctrl == alt && !typing);
        match code {
            KeyCode::Char(',') if anywhere => {
                if self.settings.open {
                    self.close_settings();
                } else {
                    self.open_settings();
                }
                return true;
            }
            KeyCode::Char('?') if anywhere => {
                self.settings.keys = Some(0);
                self.dirty = true;
                return true;
            }
            _ => {}
        }
        if !self.settings.open {
            return false;
        }
        // The sidebar has the focus: its keys are its own; choosing another place leaves Settings.
        if self.sidebar.focused && self.sidebar_shown() {
            if code == KeyCode::Enter && self.sidebar.entry(self.sidebar.cursor.selected) != Some(crate::sidebar::Entry::Settings) {
                self.close_settings();
            }
            return false;
        }
        let plain = ctrl == alt;
        match code {
            KeyCode::Up | KeyCode::Char('k') if plain => self.settings_nav(Nav::Up),
            KeyCode::Down | KeyCode::Char('j') if plain => self.settings_nav(Nav::Down),
            KeyCode::PageUp => self.settings_nav(Nav::PageUp),
            KeyCode::PageDown => self.settings_nav(Nav::PageDown),
            KeyCode::Home | KeyCode::Char('g') if plain => self.settings_nav(Nav::Top),
            KeyCode::End | KeyCode::Char('G') if plain => self.settings_nav(Nav::Bottom),
            KeyCode::Enter => self.run_selected(0),
            KeyCode::Char(' ') if plain => self.run_selected(0),
            KeyCode::Right => self.run_selected(1),
            KeyCode::Left => self.run_selected(-1),
            KeyCode::Esc | KeyCode::Backspace => self.close_settings(),
            KeyCode::Char('h') if plain => self.close_settings(),
            // A place: Settings closes, and the key goes there.
            KeyCode::Char('1'..='9' | '/') => {
                self.close_settings();
                return false;
            }
            // Keys that act on the list under Settings do nothing here.
            KeyCode::Char('a' | 'A' | 'x' | 'P' | 'S' | 'F' | '.') | KeyCode::Delete if plain => {}
            // The rest are the player's own (n, p, +, -, s, r, o, m, l, b, Tab, q...).
            _ => return false,
        }
        self.dirty = true;
        true
    }

    fn settings_nav(&mut self, nav: Nav) {
        let i = self.settings.cursor.selected;
        let last = ROWS.len().saturating_sub(1);
        let page = self.rows.max(1);
        let next = |from: usize| (from..ROWS.len()).find(|&j| selectable(j));
        let prev = |from: usize| (0..=from.min(last)).rev().find(|&j| selectable(j));
        let to = match nav {
            Nav::Up => i.checked_sub(1).and_then(prev),
            Nav::Down => next(i + 1),
            Nav::PageUp => prev(i.saturating_sub(page)).or_else(|| next(0)),
            Nav::PageDown => next((i + page).min(last)).or_else(|| prev(last)),
            Nav::Top => next(0),
            Nav::Bottom => prev(last),
        };
        if let Some(to) = to {
            self.settings.cursor.selected = to;
        }
        self.fit_settings();
        self.maybe_check_about();
    }

    /// Keeps the selected item in view, with what only says something above it (its section's
    /// heading, the figures before it) when there is room.
    pub(crate) fn fit_settings(&mut self) {
        let rows = self.rows.max(1);
        let c = &mut self.settings.cursor;
        c.fit(ROWS.len(), rows);
        let mut lead = 0;
        while lead < 4.min(rows - 1) && c.selected > lead && !selectable(c.selected - lead - 1) {
            lead += 1;
        }
        c.top = c.top.min(c.selected - lead);
    }

    /// The selected item's action: `step` 0 for Enter and Space, 1 for Right, -1 for Left.
    fn run_selected(&mut self, step: i8) {
        if let Some(Row::Item(item)) = ROWS.get(self.settings.cursor.selected).copied() {
            self.run_item(item, step);
        }
    }

    pub(crate) fn run_item(&mut self, item: Item, step: i8) {
        self.dirty = true;
        let choose = step != 0;
        match item {
            // Toggles: any of Enter, Space, Left and Right flips them.
            Item::Autoplay => self.toggle_autoplay(),
            Item::WarmUp => {
                let on = !self.settings.warm_up;
                self.settings.warm_up = on;
                // On keeps the engine warm from now on, as at the start; off stops warming it.
                self.auto_warm = on;
                self.status = Some(if on {
                    "Warm-up on: playback is prepared as Prestissimo starts".into()
                } else {
                    "Warm-up off: the first song after starting takes a few seconds longer".into()
                });
            }
            Item::Lyrics => {
                self.settings.lyrics = !self.settings.lyrics;
                self.status = Some(if self.settings.lyrics {
                    "Lyrics open when Prestissimo starts (l shows or hides them now)".into()
                } else {
                    "Lyrics stay closed when Prestissimo starts (l shows them)".into()
                });
            }
            Item::HideExplicit => self.toggle_hide_explicit(),
            Item::Sidebar => {
                self.browse_key(KeyCode::Char('b'));
            }
            // Options: Enter and Right go forward, Left back.
            Item::AutoSync => {
                self.settings.auto_sync = cycle(&AutoSync::ALL, self.settings.auto_sync, step);
                self.reschedule();
                self.status = Some(match self.settings.auto_sync {
                    AutoSync::Off => "Auto sync off: the library syncs when Prestissimo starts, or with Sync now".into(),
                    every => format!("Your library syncs every {} while Prestissimo runs", every.label().trim_start_matches("1 ")),
                });
            }
            Item::OpenOn => {
                self.settings.open_on = cycle(&OpenOn::ALL, self.settings.open_on, step);
                self.status = Some(match self.settings.open_on {
                    OpenOn::Last => "Prestissimo opens where you left it".into(),
                    o => format!("Prestissimo opens on {}", o.label()),
                });
            }
            // Actions: Enter and Space only.
            _ if choose => {}
            Item::SignInAgain => self.sign_in_again(),
            Item::SignOut => {
                if self.settings.worker.is_some() {
                    self.settings.confirm = Some(Confirm::SignOut);
                } else {
                    self.status = Some("Signing out is not available here: run `prestissimo setup --sign-out`".into());
                }
            }
            Item::ChooseOutput => self.open_target(
                APP_VOLUME_SETTINGS,
                "Windows' app volume settings are open: while a song plays, pick an output for prestissimo-engine",
            ),
            Item::SoundSettings => self.open_target(SOUND_SETTINGS, "Windows' sound settings are open"),
            Item::SyncNow => self.sync_now(),
            Item::Assistant(a) => self.assistant_enter(a),
            Item::CheckUpdates => {
                self.settings.update_asked = true;
                self.ask_update();
            }
            Item::CopyUpdateCommand => {
                self.ask_settings_worker(Request::Copy { text: UPDATE_COMMAND.into(), said: "The update command is on the clipboard: paste it into PowerShell".into() });
            }
            Item::Keys => self.settings.keys = Some(0),
            Item::Help => self.open_target(HELP_URL, "Prestissimo's README is open in your browser"),
            Item::SignedIn | Item::Storefront | Item::SoundOutput | Item::LastSynced | Item::SongCount | Item::Version => {}
        }
    }

    fn toggle_hide_explicit(&mut self) {
        let hide = !self.settings.hide_explicit;
        self.settings.hide_explicit = hide;
        // Search afresh: the library's results now, Apple Music's again (its worker remembers
        // them, so that is quick).
        self.search.catalog = Default::default();
        self.search.dirty = !self.search.query.trim().is_empty();
        // Pages: with it on, their explicit songs leave at once (the ones opened on top too, so
        // `P` and `S` on an artist's page never play one); either way they are asked for again
        // (the browse worker remembers them, so that is quick).
        self.explicit_changed(hide);
        // An album opened from search.
        if hide {
            let rows = self.open_rows();
            if let Some(a) = self.search.album.as_mut() {
                a.open.songs.retain(|s| !s.explicit);
                a.open.cursor.fit(a.open.songs.len(), rows);
            }
        }
        self.status = Some(if hide {
            "Explicit songs are hidden from search, pages, Autoplay and stations".into()
        } else {
            "Explicit songs show again".into()
        });
    }

    fn sign_in_again(&mut self) {
        if self.sign_in_open {
            self.status = Some("Apple's sign-in window is open already".into());
            return;
        }
        match self.sign_in.as_mut() {
            Some(open) => {
                open();
                self.sign_in_open = true;
                self.sign_in_declined = false;
                self.status = Some("Apple's sign-in window is open: sign in there".into());
            }
            None => self.status = Some("Signing in is not available here: run `prestissimo setup`".into()),
        }
    }

    /// A sync asked for here has not finished, and has not taken past [`SYNC_PATIENCE`].
    fn sync_under_way(&self) -> bool {
        self.settings.library.syncing && self.settings.sync_started.is_some_and(|t| now_unix().saturating_sub(t) < SYNC_PATIENCE.as_secs())
    }

    fn sync_now(&mut self) {
        if self.sync_under_way() {
            self.status = Some("Your library is syncing already".into());
            return;
        }
        match self.settings.sync.as_mut().map(|sync| sync()) {
            Some(true) => {
                self.settings.library.syncing = true;
                self.settings.sync_started = Some(now_unix());
                self.reschedule();
                self.status = Some("Syncing your library...".into());
            }
            // The library's background work is gone: nothing would answer.
            Some(false) => self.status = Some("Syncing is not available right now: restart Prestissimo".into()),
            None => self.status = Some("Syncing is not available here".into()),
        }
    }

    fn assistant_enter(&mut self, a: Assistant) {
        if self.settings.worker.is_none() {
            self.status = Some("AI assistants are connected with `prestissimo connect` here".into());
            return;
        }
        let link = self.settings.link(a).clone();
        match (a, link) {
            (_, Link::Working(_) | Link::Checking) => self.status = Some(format!("{}: one moment...", a.name())),
            (Assistant::ClaudeWeb, Link::Known(Status::Connected)) => self.settings.confirm = Some(Confirm::Unlink(a)),
            (Assistant::ClaudeWeb, _) => {
                self.ask_settings_worker(Request::Copy {
                    text: WEB_COMMAND.into(),
                    said: format!("Run `{WEB_COMMAND}` in a terminal (it is on the clipboard): it sets up your own relay on Cloudflare"),
                });
            }
            (_, Link::Known(Status::Connected)) => self.change_assistant(a, false),
            _ => self.change_assistant(a, true),
        }
    }

    /// Connects or disconnects one assistant on the worker.
    fn change_assistant(&mut self, a: Assistant, connect: bool) {
        let request = if connect { Request::Connect(a) } else { Request::Disconnect(a) };
        if self.ask_settings_worker(request) {
            self.settings.assistants[index(a)] = Link::Working(if connect { "Connecting..." } else { "Disconnecting..." });
        }
    }

    fn open_target(&mut self, target: &str, said: &str) {
        self.ask_settings_worker(Request::Open { target: target.into(), said: said.into() });
    }

    /// Hands a request to the worker; false (with a word on the status line) without one.
    fn ask_settings_worker(&mut self, request: Request) -> bool {
        self.dirty = true;
        match self.settings.worker.as_mut() {
            Some(ask) => {
                ask(request);
                true
            }
            None => {
                self.status = Some("Not available here".into());
                false
            }
        }
    }

    fn ask_account(&mut self) {
        if let Some(ask) = self.settings.worker.as_mut() {
            ask(Request::Account);
            self.settings.account = Account::Checking;
        }
    }

    /// Asks about the AI assistants unless that was done in the last [`ASSISTANTS_FRESH`]
    /// (`always`: whatever the time).
    fn ask_assistants(&mut self, always: bool) {
        let fresh = self.settings.assistants_asked.is_some_and(|t| t.elapsed() < ASSISTANTS_FRESH);
        if fresh && !always {
            return;
        }
        let Some(ask) = self.settings.worker.as_mut() else { return };
        ask(Request::Assistants);
        self.settings.assistants_asked = Some(Instant::now());
        for link in self.settings.assistants.iter_mut() {
            if matches!(link, Link::Unknown) {
                *link = Link::Checking;
            }
        }
    }

    fn ask_update(&mut self) {
        if let Some(ask) = self.settings.worker.as_mut() {
            ask(Request::CheckUpdate);
            self.settings.update = Check::Checking;
        } else {
            self.status = Some("Checking for updates is not available here".into());
        }
    }

    /// The update check runs by itself the first time the cursor reaches About and help.
    fn maybe_check_about(&mut self) {
        let in_about = section_of(self.settings.cursor.selected) == Some(Section::About);
        if in_about && self.settings.update == Check::NotChecked && self.settings.worker.is_some() {
            self.ask_update();
        }
    }

    fn refresh_library_info(&mut self) {
        let songs = self.catalog.song_count().ok();
        let last = self.catalog.last_synced();
        let info = &mut self.settings.library;
        info.songs = songs;
        info.last_synced = last;
    }

    /// The last sync as the timer counts it: the library's, or a sync under way that started later.
    fn last_sync_for_schedule(&self) -> Option<u64> {
        let synced = self.settings.library.last_synced.as_deref().and_then(iso8601_to_unix);
        match (synced, self.settings.sync_started) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    /// Tells the auto sync timer when the next sync is due.
    fn reschedule(&mut self) {
        let schedule = Schedule { last: self.last_sync_for_schedule(), every: self.settings.auto_sync };
        if let Some(tell) = self.settings.schedule.as_mut() {
            tell(schedule);
        }
    }

    // ---- answers ----

    /// The library synced (crate::inbox::Update::LibraryChanged): its figures are read again and
    /// the next auto sync counts from now.
    pub(crate) fn library_synced(&mut self) {
        self.settings.library.syncing = false;
        self.refresh_library_info();
        self.reschedule();
    }

    /// A sync could not be done (not signed in, offline, the library unreadable): Sync now is
    /// ready again at once; the reason is on the status line.
    pub(crate) fn library_sync_failed(&mut self) {
        self.settings.library.syncing = false;
        self.dirty = true;
    }

    /// Apple's sign-in window closed: the account is asked about again.
    pub(crate) fn account_changed(&mut self) {
        if self.settings.account != Account::Unknown || self.settings.open {
            self.ask_account();
        }
    }

    /// An answer from the worker ([`Update::Settings`]).
    pub(crate) fn settings_outcome(&mut self, outcome: Outcome) {
        self.dirty = true;
        match outcome {
            Outcome::Account { signed_in, storefront } => {
                self.settings.account = if signed_in {
                    Account::SignedIn { storefront: storefront.unwrap_or_else(|| Err("Not known".into())) }
                } else {
                    Account::SignedOut
                };
            }
            Outcome::Assistants(list) => {
                for (a, status) in list {
                    let link = &mut self.settings.assistants[index(a)];
                    // A change under way answers for itself.
                    if !matches!(link, Link::Working(_)) {
                        *link = Link::Known(status);
                    }
                }
            }
            Outcome::Changed { assistant, said, statuses } => {
                for (a, status) in statuses {
                    self.settings.assistants[index(a)] = Link::Known(status);
                }
                self.settings.assistants_asked = Some(Instant::now());
                if matches!(self.settings.link(assistant), Link::Working(_)) {
                    // No word on where it stands now: asked again.
                    self.settings.assistants[index(assistant)] = Link::Unknown;
                    self.ask_assistants(true);
                }
                let message = match said {
                    Ok(m) if m.is_empty() => format!("{}: done", assistant.name()),
                    Ok(m) => m,
                    Err(why) => format!("{}: {why}", assistant.name()),
                };
                self.background_status(message);
            }
            Outcome::SignedOut(Ok(message)) => {
                self.settings.account = Account::SignedOut;
                self.stop_for_sign_out();
                self.background_status(message);
            }
            Outcome::SignedOut(Err(why)) => self.background_status(format!("Signing out failed: {why}")),
            Outcome::Update(check) => {
                if std::mem::take(&mut self.settings.update_asked) {
                    let message = match &check {
                        UpdateCheck::Same => format!("Prestissimo {VERSION} is up to date"),
                        UpdateCheck::Newer(v) => format!("Version {v} is out: Copy the update command and run it in PowerShell"),
                        UpdateCheck::Older(v) => format!("Up to date: this build ({VERSION}) is newer than the latest release ({v})"),
                        UpdateCheck::NoRelease => "No release of Prestissimo is published yet".into(),
                        UpdateCheck::Failed(why) => format!("Could not check for updates: {why}"),
                    };
                    self.background_status(message);
                }
                self.settings.update = Check::Done(check);
            }
            Outcome::Done(Ok(message)) => {
                if !message.is_empty() {
                    self.background_status(message);
                }
            }
            Outcome::Done(Err(why)) => self.background_status(why),
        }
    }

    /// After signing out: playback stops and the engine goes (it holds the old sign-in), and
    /// nothing is sent to it by itself until the user plays something; that play brings Apple's
    /// sign-in window.
    fn stop_for_sign_out(&mut self) {
        let alive = self.player.engine_alive;
        if self.player.state != PlayState::Stopped {
            if alive {
                self.send(Command::Stop);
            }
            let p = &mut self.player;
            p.state = PlayState::Stopped;
            p.position = 0.0;
            p.shown = 0.0;
            p.at = None;
            p.report_due = None;
            p.last_error = None;
            // Reports still in flight about the song are stale.
            p.hold = Hold::Released;
        }
        if alive {
            self.send(Command::Shutdown);
            self.player.engine_alive = false;
        }
        self.player.halted = true;
        self.sign_in_declined = true;
        self.last_prefetch = None;
        self.autoplay_resume = false;
    }

    // ---- Hide explicit songs ----

    /// A background answer without its explicit songs, when Hide explicit songs is on: Apple
    /// Music's search answers (and an album's tracks opened from them), pages and Autoplay's songs.
    /// A station's songs are filtered where they arrive (see [`crate::pages`]: a batch the filter
    /// emptied asks for more). Everything else passes as it came.
    pub(crate) fn hide_explicit_in(&self, update: Update) -> Update {
        if !self.settings.hide_explicit {
            return update;
        }
        let clean = |item: &PageItem| !matches!(item, PageItem::Song(s) if s.explicit);
        match update {
            Update::CatalogResults { query, mut found } => {
                found.songs.retain(|s| !s.explicit);
                found.top.retain(clean);
                Update::CatalogResults { query, found }
            }
            Update::CatalogAlbumTracks { album_id, songs } => Update::CatalogAlbumTracks { album_id, songs: self.without_explicit(songs) },
            Update::AutoplaySongs { seed, songs } => Update::AutoplaySongs { seed, songs: self.without_explicit(songs) },
            Update::Page { key, page } => Update::Page { key, page: page.map(|p| self.page_without_explicit(p)) },
            other => other,
        }
    }

    /// `songs` without the explicit ones, when Hide explicit songs is on.
    pub(crate) fn without_explicit(&self, mut songs: Vec<Song>) -> Vec<Song> {
        if self.settings.hide_explicit {
            songs.retain(|s| !s.explicit);
        }
        songs
    }

    /// A page without its explicit songs, when Hide explicit songs is on.
    pub(crate) fn page_without_explicit(&self, mut page: Page) -> Page {
        if self.settings.hide_explicit {
            for shelf in &mut page.shelves {
                shelf.items.retain(|item| !matches!(item, PageItem::Song(s) if s.explicit));
            }
        }
        page
    }

    /// The search view's library results without the explicit ones, when Hide explicit songs is on.
    pub(crate) fn drop_explicit_results(&mut self) {
        if self.settings.hide_explicit {
            self.search.results.retain(|s| !s.explicit);
        }
    }

    // ---- the saved state ----

    /// `base` (the app's own fields) with Settings' choices.
    pub(crate) fn settings_saved(&self, base: Saved) -> Saved {
        let s = &self.settings;
        Saved { lyrics: s.lyrics, hide_explicit: s.hide_explicit, warm_up: s.warm_up, auto_sync: s.auto_sync, open_on: s.open_on, ..base }
    }
}

/// The next (`step` 0 or 1) or previous (-1) of `all` after `now`, round.
fn cycle<T: Copy + PartialEq>(all: &[T], now: T, step: i8) -> T {
    let i = all.iter().position(|x| *x == now).unwrap_or(0);
    let n = all.len();
    let j = if step < 0 { (i + n - 1) % n } else { (i + 1) % n };
    all[j]
}

// ---------------------------------------------------------------------------------------------
// The worker
// ---------------------------------------------------------------------------------------------

/// What the app asks the settings worker for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Whether a sign-in is saved, and the account's storefront.
    Account,
    /// Every AI assistant's status.
    Assistants,
    Connect(Assistant),
    Disconnect(Assistant),
    /// `prestissimo setup --sign-out`'s work.
    SignOut,
    /// One GET to [`RELEASES_URL`].
    CheckUpdate,
    /// Puts `text` on the clipboard; `said` goes to the status line.
    Copy { text: String, said: String },
    /// Opens a URL or a Windows settings page; `said` goes to the status line.
    Open { target: String, said: String },
}

/// The worker's answers (through the inbox as [`Update::Settings`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Account { signed_in: bool, storefront: Option<Result<(String, String), String>> },
    Assistants(Vec<(Assistant, Status)>),
    /// A connect or disconnect finished: what it said, then every status read afresh.
    Changed { assistant: Assistant, said: Result<String, String>, statuses: Vec<(Assistant, Status)> },
    SignedOut(Result<String, String>),
    Update(UpdateCheck),
    /// A copy or an open finished: a word for the status line.
    Done(Result<String, String>),
}

/// What the worker does, behind a trait so tests never touch the network, the clipboard, the
/// real configs or the saved sign-in.
pub trait Jobs {
    /// Whether a sign-in is saved; then the storefront's code and name (or why not).
    fn account(&mut self) -> (bool, Option<Result<(String, String), String>>);
    fn assistants(&mut self) -> Vec<(Assistant, Status)>;
    fn connect(&mut self, a: Assistant) -> Result<String, String>;
    fn disconnect(&mut self, a: Assistant) -> Result<String, String>;
    /// Deletes the saved sign-in; what happened, on one line.
    fn sign_out(&mut self) -> Result<String, String>;
    /// GitHub's answer to [`RELEASES_URL`]: its HTTP status and body.
    fn latest_release(&mut self) -> Result<(u16, String), String>;
    fn copy(&mut self, text: &str) -> Result<(), String>;
    fn open(&mut self, target: &str) -> Result<(), String>;
}

/// Runs one request.
pub fn answer<J: Jobs + ?Sized>(jobs: &mut J, request: Request) -> Outcome {
    match request {
        Request::Account => {
            let (signed_in, storefront) = jobs.account();
            Outcome::Account { signed_in, storefront }
        }
        Request::Assistants => Outcome::Assistants(jobs.assistants()),
        Request::Connect(a) => {
            let said = jobs.connect(a);
            Outcome::Changed { assistant: a, said, statuses: jobs.assistants() }
        }
        Request::Disconnect(a) => {
            let said = jobs.disconnect(a);
            Outcome::Changed { assistant: a, said, statuses: jobs.assistants() }
        }
        Request::SignOut => {
            let said = jobs.sign_out();
            if said.is_ok() {
                // Every worker's Apple Music client holds the old token: each is made afresh
                // (finding no token) the next time it is needed.
                crate::signin::sign_in_changed();
            }
            Outcome::SignedOut(said)
        }
        Request::CheckUpdate => Outcome::Update(match jobs.latest_release() {
            Ok((status, body)) => update_verdict(status, &body, VERSION),
            Err(why) => UpdateCheck::Failed(why),
        }),
        Request::Copy { text, said } => Outcome::Done(jobs.copy(&text).map(|()| said).map_err(|why| format!("Copying failed: {why}"))),
        Request::Open { target, said } => Outcome::Done(jobs.open(&target).map(|()| said).map_err(|why| format!("{target} could not be opened: {why}"))),
    }
}

/// What a request that panicked (a bug) answers, so the app is never left waiting.
fn failed(request: &Request) -> Outcome {
    let why = || Err("it failed unexpectedly".to_string());
    match request {
        Request::Account => Outcome::Account { signed_in: false, storefront: None },
        Request::Assistants => Outcome::Assistants(Vec::new()),
        Request::Connect(a) | Request::Disconnect(a) => Outcome::Changed { assistant: *a, said: why(), statuses: Vec::new() },
        Request::SignOut => Outcome::SignedOut(why()),
        Request::CheckUpdate => Outcome::Update(UpdateCheck::Failed("it failed unexpectedly".into())),
        Request::Copy { .. } | Request::Open { .. } => Outcome::Done(why()),
    }
}

/// Starts the settings worker on this PC; returns where its requests go.
pub fn start(notifier: Notifier) -> Sender<Request> {
    start_with(SystemJobs, notifier)
}

/// [`start`] with the jobs given (fakes in tests). One thread, asleep on its channel between
/// requests; it ends when the app lets go of the sender.
pub fn start_with<J: Jobs + Send + 'static>(mut jobs: J, notifier: Notifier) -> Sender<Request> {
    let (tx, rx) = mpsc::channel::<Request>();
    let _ = std::thread::Builder::new().name("settings".into()).spawn(move || {
        for request in rx {
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| answer(&mut jobs, request.clone()))).unwrap_or_else(|_| failed(&request));
            notifier.send(Update::Settings(outcome));
        }
    });
    tx
}

/// The real PC's jobs.
pub struct SystemJobs;

impl Jobs for SystemJobs {
    fn account(&mut self) -> (bool, Option<Result<(String, String), String>>) {
        if !prestissimo_apple::has_user_token() {
            return (false, None);
        }
        let storefront = prestissimo_apple::Client::new().map_err(|e| reason(&e)).map(|c| {
            let code = c.storefront.clone();
            let name = c
                .api_get(&format!("/v1/storefronts/{code}"), &[])
                .ok()
                .and_then(|v| v["data"][0]["attributes"]["name"].as_str().map(str::to_owned))
                .unwrap_or_default();
            (code, name)
        });
        (true, Some(storefront))
    }

    fn assistants(&mut self) -> Vec<(Assistant, Status)> {
        crate::setup::ai_clients::system_statuses()
    }

    fn connect(&mut self, a: Assistant) -> Result<String, String> {
        crate::setup::ai_clients::system_connect(a)
    }

    fn disconnect(&mut self, a: Assistant) -> Result<String, String> {
        crate::setup::ai_clients::system_disconnect(a)
    }

    fn sign_out(&mut self) -> Result<String, String> {
        let token = crate::setup::token_path().map_err(|e| format!("{e:#}"))?;
        let profile = crate::login::Config::apple().user_data;
        let env = std::env::var("PRESTISSIMO_USER_TOKEN").is_ok_and(|t| !t.trim().is_empty());
        let mut out = Vec::new();
        crate::setup::sign_out(&token, &profile, env, &mut out).map_err(|e| format!("{e:#}"))?;
        Ok(String::from_utf8_lossy(&out).lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" "))
    }

    fn latest_release(&mut self) -> Result<(u16, String), String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(15)))
            .user_agent(format!("prestissimo/{VERSION}"))
            .build()
            .into();
        let mut resp = agent
            .get(RELEASES_URL)
            .header("Accept", "application/vnd.github+json")
            .call()
            .map_err(|e| format!("GitHub could not be reached ({e})"))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| format!("GitHub's answer could not be read ({e})"))?;
        Ok((status, body))
    }

    fn copy(&mut self, text: &str) -> Result<(), String> {
        crate::actions::copy_to_clipboard(text)
    }

    fn open(&mut self, target: &str) -> Result<(), String> {
        open_target(target)
    }
}

/// Opens a URL or a Windows settings page (`ms-settings:...`) with the shell, as a click would.
pub fn open_target(target: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                window: *mut c_void,
                operation: *const u16,
                file: *const u16,
                parameters: *const u16,
                directory: *const u16,
                show: i32,
            ) -> *mut c_void;
        }
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
        // SAFETY: NUL-terminated strings that outlive the call; 1 is SW_SHOWNORMAL.
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), operation.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        if (r as isize) <= 32 {
            return Err(format!("Windows answered {}", r as isize));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open").arg(target).spawn().map(drop).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// Auto sync
// ---------------------------------------------------------------------------------------------

/// Starts the auto sync timer: a thread asleep until the next sync is due (by the last
/// [`Schedule`] it was sent), which then calls `sync` (the same resync as Sync now) and sleeps
/// again. Off, it sleeps until told otherwise. It ends when the app lets go of the sender.
pub fn start_auto_sync(sync: impl FnMut() + Send + 'static) -> Sender<Schedule> {
    start_auto_sync_with(sync, now_unix)
}

fn start_auto_sync_with(mut sync: impl FnMut() + Send + 'static, clock: fn() -> u64) -> Sender<Schedule> {
    let (tx, rx) = mpsc::channel::<Schedule>();
    let _ = std::thread::Builder::new().name("auto-sync".into()).spawn(move || {
        let mut plan: Option<Schedule> = None;
        loop {
            let wait = plan.and_then(|p| due_in(p.last, p.every, clock()));
            let told = match wait {
                None => match rx.recv() {
                    Ok(s) => s,
                    Err(_) => return,
                },
                Some(d) => match rx.recv_timeout(d) {
                    Ok(s) => s,
                    Err(RecvTimeoutError::Timeout) => {
                        sync();
                        // Counted from now until the app says when the sync finished.
                        if let Some(p) = plan.as_mut() {
                            p.last = Some(clock());
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                },
            };
            plan = Some(told);
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FakeCatalog;
    use crate::engine::RecordingEngine;
    use crate::inbox::inbox;
    use crate::app::View;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use prestissimo_apple::browse::{Shelf, Station};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    type TestApp = App<FakeCatalog, RecordingEngine>;
    type Asked = Rc<RefCell<Vec<Request>>>;

    fn song(i: usize, explicit: bool) -> Song {
        Song {
            catalog_id: Some(format!("c{i}")),
            library_id: Some(format!("i.{i}")),
            name: format!("Song {i:03}"),
            artist: format!("Artist {}", i % 3),
            album: format!("Album {}", i / 4),
            duration_ms: 200_000,
            explicit,
            ..Default::default()
        }
    }

    fn app_with(saved: Saved) -> TestApp {
        let songs = (0..12).map(|i| song(i, i % 2 == 1)).collect();
        let mut app = App::new(FakeCatalog::new(songs), RecordingEngine::default(), saved);
        app.resize(120, 50);
        app
    }

    fn app() -> TestApp {
        app_with(Saved { view: View::Songs, ..Saved::default() })
    }

    /// An app with a recording worker.
    fn with_worker(saved: Saved) -> (TestApp, Asked) {
        let mut app = app_with(saved);
        let asked: Asked = Rc::default();
        let a = asked.clone();
        app.set_settings_worker(move |r| a.borrow_mut().push(r));
        (app, asked)
    }

    fn key(app: &mut TestApp, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        app.prepare();
    }

    fn ch(app: &mut TestApp, c: char) {
        key(app, KeyCode::Char(c));
    }

    fn alt(app: &mut TestApp, c: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
        app.prepare();
    }

    /// Puts the cursor on `item` (Settings open).
    fn select(app: &mut TestApp, item: Item) {
        if !app.settings_open() {
            ch(app, ',');
        }
        let to = row_of(item);
        key(app, KeyCode::Home);
        for _ in 0..ROWS.len() {
            if app.settings.cursor.selected == to {
                return;
            }
            key(app, KeyCode::Down);
        }
        panic!("{item:?} cannot be selected");
    }

    fn selected(app: &TestApp) -> Option<Item> {
        match ROWS.get(app.settings.cursor.selected) {
            Some(Row::Item(i)) => Some(*i),
            _ => None,
        }
    }

    fn screen(app: &TestApp, w: u16, h: u16) -> Vec<String> {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        crate::ui::draw(&mut buf, area, app);
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect()).collect()
    }

    fn temp_state(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("prestissimo-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("state.json")
    }

    #[test]
    fn comma_opens_settings_from_anywhere_and_alt_comma_while_typing() {
        let mut app = app();
        ch(&mut app, ',');
        assert!(app.settings_open());
        assert_eq!(selected(&app), Some(Item::SignInAgain), "the first item that does something");
        ch(&mut app, ',');
        assert!(!app.settings_open(), "`,` again goes back");
        // Typing a search: `,` is text, Alt+, opens Settings.
        ch(&mut app, '/');
        ch(&mut app, ',');
        assert_eq!(app.search_query(), ",");
        assert!(!app.settings_open());
        alt(&mut app, ',');
        assert!(app.settings_open() && !app.search_focused());
        // Esc goes back to the view it covered; a digit goes to that view.
        key(&mut app, KeyCode::Esc);
        assert!(!app.settings_open());
        assert_eq!(app.view(), View::Search);
        ch(&mut app, ',');
        ch(&mut app, '9');
        assert!(!app.settings_open());
        assert_eq!(app.view(), View::Queue);
        // Keys that act on the list under it do nothing while it is open; playback keys work.
        ch(&mut app, ',');
        let queue = app.queue().len();
        ch(&mut app, 'a');
        ch(&mut app, '+');
        assert_eq!(app.queue().len(), queue);
        assert_eq!(app.volume_percent(), 55, "volume works from Settings");
        assert!(app.settings_open());
        // Left and Right never seek from Settings.
        key(&mut app, KeyCode::Right);
        assert!(!app.engine().sent.iter().any(|c| matches!(c, Command::Seek { .. })));
    }

    #[test]
    fn the_cursor_steps_over_headings_and_figures_and_keeps_the_heading_in_view() {
        let mut app = app();
        app.resize(120, 14); // 7 list rows
        ch(&mut app, ',');
        let mut seen = Vec::new();
        for _ in 0..ROWS.len() {
            seen.push(selected(&app).unwrap());
            key(&mut app, KeyCode::Down);
        }
        seen.dedup();
        let expected: Vec<Item> =
            ROWS.iter().filter_map(|r| if let Row::Item(i) = r { Some(*i) } else { None }).filter(|i| i.selectable()).collect();
        assert_eq!(seen, expected, "every item that does something, in order, nothing else");
        // At the bottom the About heading is in view above Check for updates.
        key(&mut app, KeyCode::Home);
        assert_eq!(app.settings.cursor.top, 0, "the Account heading shows");
        select(&mut app, Item::Autoplay);
        let c = app.settings.cursor;
        assert!(c.top <= row_of(Item::Autoplay) - 1, "the Playback heading is in view: {c:?}");
        key(&mut app, KeyCode::End);
        assert_eq!(selected(&app), Some(Item::Help));
        key(&mut app, KeyCode::PageUp);
        assert!(selected(&app).is_some_and(Item::selectable));
    }

    #[test]
    fn every_toggle_and_option_round_trips_through_the_saved_state() {
        let path = temp_state("round-trip");
        let mut app = app_with(Saved { view: View::Albums, ..Saved::default() });
        let before = app.saved();
        assert_eq!((before.lyrics, before.hide_explicit, before.warm_up), (false, false, true));
        for item in [Item::Autoplay, Item::WarmUp, Item::Lyrics, Item::HideExplicit, Item::Sidebar] {
            select(&mut app, item);
            key(&mut app, KeyCode::Enter);
        }
        select(&mut app, Item::AutoSync);
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Right);
        select(&mut app, Item::OpenOn);
        key(&mut app, KeyCode::Left);
        let saved = app.saved();
        let want = Saved {
            autoplay: false,
            warm_up: false,
            lyrics: true,
            hide_explicit: true,
            sidebar: false,
            auto_sync: AutoSync::SixHours,
            open_on: OpenOn::Last,
            ..before
        };
        assert_eq!(saved, want);
        crate::state::save(&path, &saved).unwrap();
        let loaded = crate::state::load(&path);
        assert_eq!(loaded, want, "everything survives a restart");
        // A new app starts with them: the lyrics pane open, on the last screen.
        let again = App::new(FakeCatalog::demo(10), RecordingEngine::default(), Saved { view: loaded.start_view(), ..loaded });
        assert!(again.lyrics_shown());
        assert_eq!(again.view(), View::Albums);
        assert_eq!(again.saved(), want);
        assert_eq!(again.settings_value(Item::AutoSync), ("6 hours".to_string(), Tone::Choice));
        assert_eq!(again.settings_value(Item::OpenOn), ("Last screen".to_string(), Tone::Choice));
        assert_eq!(again.settings_value(Item::HideExplicit).1, Tone::On);
        // Each again: back to how it was.
        for item in [Item::Autoplay, Item::WarmUp, Item::Lyrics, Item::HideExplicit, Item::Sidebar] {
            select(&mut app, item);
            key(&mut app, KeyCode::Char(' '));
        }
        select(&mut app, Item::AutoSync);
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Left);
        select(&mut app, Item::OpenOn);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.saved(), before);
        // Options go round.
        assert_eq!(cycle(&AutoSync::ALL, AutoSync::Day, 1), AutoSync::Off);
        assert_eq!(cycle(&OpenOn::ALL, OpenOn::Home, -1), OpenOn::Last);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_old_state_file_starts_the_app_with_every_settings_default() {
        let path = temp_state("old");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"volume": 0.25, "view": "queue", "autoplay": true, "sidebar": true}"#).unwrap();
        let loaded = crate::state::load(&path);
        let app = App::new(FakeCatalog::demo(10), RecordingEngine::default(), Saved { view: loaded.start_view(), ..loaded });
        assert_eq!(app.view(), View::Home, "Open on: Home, as before");
        assert!(!app.lyrics_shown());
        assert_eq!(app.settings_value(Item::HideExplicit), ("Off".to_string(), Tone::Off));
        assert_eq!(app.settings_value(Item::WarmUp), ("On".to_string(), Tone::On));
        assert_eq!(app.settings_value(Item::AutoSync), ("Off".to_string(), Tone::Choice));
        assert_eq!(app.settings_value(Item::OpenOn), ("Home".to_string(), Tone::Choice));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn hidden_explicit_songs_leave_search_pages_autoplay_and_stations() {
        let mut app = app();
        let (n, inbox) = inbox();
        app.set_inbox(inbox);
        let deliver = |app: &mut TestApp, u: Update| {
            n.send(u);
            app.poll_inbox();
            app.prepare();
        };
        let pages: Rc<RefCell<Vec<crate::pages::BrowseRequest>>> = Rc::default();
        let p = pages.clone();
        app.set_browse_source(move |r| p.borrow_mut().push(r));
        let autoplay: Rc<RefCell<Vec<crate::autoplay::Request>>> = Rc::default();
        let a = autoplay.clone();
        app.set_autoplay_source(move |r| a.borrow_mut().push(r));
        // Search: every song matches "song"; the odd ones are explicit.
        ch(&mut app, '/');
        for c in "song".chars() {
            ch(&mut app, c);
        }
        assert_eq!(app.search_results().len(), 12);
        key(&mut app, KeyCode::Esc);
        select(&mut app, Item::HideExplicit);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.search_results().len(), 6, "searched again without them");
        assert!(app.search_results().iter().all(|s| !s.explicit));
        // Apple Music's answers to a search, and an album's tracks opened from it.
        let found = crate::online::Found {
            songs: vec![song(100, true), song(101, false)],
            top: vec![PageItem::Song(song(102, true)), PageItem::Song(song(103, false))],
            ..Default::default()
        };
        match app.hide_explicit_in(Update::CatalogResults { query: "song".into(), found }) {
            Update::CatalogResults { found, .. } => {
                assert_eq!(found.songs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Song 101"]);
                assert!(matches!(found.top.as_slice(), [PageItem::Song(s)] if s.name == "Song 103"));
            }
            other => panic!("{other:?}"),
        }
        match app.hide_explicit_in(Update::CatalogAlbumTracks { album_id: "1".into(), songs: vec![song(104, true), song(105, false)] }) {
            Update::CatalogAlbumTracks { songs, .. } => assert_eq!(songs.len(), 1),
            other => panic!("{other:?}"),
        }
        // Pages: a shelf of songs loses the explicit ones, the rest stays.
        ch(&mut app, '1');
        let shelf = Shelf { title: "Hits".into(), items: vec![PageItem::Song(song(20, true)), PageItem::Song(song(21, false))] };
        deliver(&mut app, Update::Page { key: "home".into(), page: Ok(Page { title: "Home".into(), shelves: vec![shelf], ..Page::default() }) });
        let page = app.shown_page().unwrap();
        assert_eq!(page.page.shelves[0].items.len(), 1);
        assert!(matches!(&page.page.shelves[0].items[0], PageItem::Song(s) if s.name == "Song 021"));
        // Autoplay: the explicit songs it found never join the queue.
        ch(&mut app, '5');
        key(&mut app, KeyCode::End);
        key(&mut app, KeyCode::Enter);
        let seed = app.queue().current().unwrap().catalog_id.clone().unwrap();
        assert_eq!(autoplay.borrow().len(), 1, "the last song asks for Autoplay");
        let before = app.queue().len();
        deliver(&mut app, Update::AutoplaySongs { seed, songs: vec![song(30, true), song(31, false), song(32, true)] });
        assert_eq!(app.queue().len(), before + 1);
        assert_eq!(app.queue().entries().last().unwrap().song.name, "Song 031");
        // Stations: only the clean songs play.
        app.play_station(Station { id: "ra.1".into(), name: "Radio".into(), ..Station::default() });
        deliver(&mut app, Update::StationTracks { station_id: "ra.1".into(), songs: vec![song(40, true), song(41, false), song(42, false)] });
        let queued: Vec<&str> = app.queue().entries().iter().map(|e| e.song.name.as_str()).collect();
        assert_eq!(queued, ["Song 041", "Song 042"]);
        // Off again: they come back.
        select(&mut app, Item::HideExplicit);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.without_explicit(vec![song(1, true)]).len(), 1);
        assert!(matches!(app.hide_explicit_in(Update::StationTracks { station_id: "x".into(), songs: vec![song(1, true)] }), Update::StationTracks { songs, .. } if songs.len() == 1));
    }

    #[test]
    fn sign_out_is_asked_first_and_only_y_signs_out() {
        let (mut app, asked) = with_worker(Saved { view: View::Songs, ..Saved::default() });
        // Something plays, so signing out has playback to stop.
        ch(&mut app, '5');
        key(&mut app, KeyCode::Enter);
        app.on_engine_event(prestissimo_protocol::Event::Playing { catalog_id: "c0".into(), position: 1.0, duration: 200.0, first_audio_ms: None });
        select(&mut app, Item::SignOut);
        asked.borrow_mut().clear();
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.settings.confirm, Some(Confirm::SignOut));
        let text = screen(&app, 120, 50).join("\n");
        assert!(text.contains("Sign out of Apple Music?"), "{text}");
        // Enter (a held key) and other keys do not answer it; Esc closes it.
        key(&mut app, KeyCode::Enter);
        ch(&mut app, 'q');
        assert!(asked.borrow().is_empty() && !app.should_quit());
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.settings.confirm, None);
        assert!(app.settings_open(), "Esc closed only the question");
        // Asked again, y signs out on the worker.
        key(&mut app, KeyCode::Enter);
        ch(&mut app, 'y');
        assert_eq!(*asked.borrow(), [Request::SignOut]);
        app.engine_mut().take_sent();
        app.settings_outcome(Outcome::SignedOut(Ok("Signed out of Apple Music: the saved token and the sign-in window's data are deleted.".into())));
        assert_eq!(app.settings_value(Item::SignedIn), ("Not signed in".to_string(), Tone::Warn));
        assert_eq!(app.player().state, PlayState::Stopped);
        assert_eq!(app.engine_mut().take_sent(), [Command::Stop, Command::Shutdown], "the engine forgets the sign-in");
        assert!(app.status().unwrap().starts_with("Signed out"));
        // Nothing goes to the engine by itself now; the user's next play does.
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Down);
        assert!(app.engine_mut().take_sent().iter().all(|c| !matches!(c, Command::Warm { .. } | Command::Prefetch { .. })));
        // Without a worker, Sign out says how instead of asking.
        let mut bare = app_with(Saved::default());
        select(&mut bare, Item::SignOut);
        key(&mut bare, KeyCode::Enter);
        assert_eq!(bare.settings.confirm, None);
        assert!(bare.status().unwrap().contains("--sign-out"));
    }

    #[test]
    fn the_account_shows_what_the_worker_found() {
        let (mut app, asked) = with_worker(Saved::default());
        ch(&mut app, ',');
        assert_eq!(asked.borrow()[0], Request::Account);
        assert!(asked.borrow().contains(&Request::Assistants));
        assert_eq!(app.settings_value(Item::SignedIn).0, "Checking...");
        app.settings_outcome(Outcome::Account { signed_in: true, storefront: Some(Ok(("au".into(), "Australia".into()))) });
        assert_eq!(app.settings_value(Item::SignedIn), ("Signed in".to_string(), Tone::Good));
        assert_eq!(app.settings_value(Item::Storefront).0, "AU · Australia");
        // Opening again does not ask about the account again.
        ch(&mut app, ',');
        asked.borrow_mut().clear();
        ch(&mut app, ',');
        assert!(!asked.borrow().contains(&Request::Account));
        // Sign in again opens Apple's window through the app's sign-in.
        let opened = Rc::new(RefCell::new(0));
        let o = opened.clone();
        app.set_sign_in(move || *o.borrow_mut() += 1);
        select(&mut app, Item::SignInAgain);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert_eq!(*opened.borrow(), 1, "one window at a time");
        assert!(app.sign_in_open());
        assert_eq!(app.settings_value(Item::SignInAgain).0, "Apple's sign-in window is open");
    }

    #[test]
    fn ai_assistants_connect_and_disconnect_on_the_worker() {
        let (mut app, asked) = with_worker(Saved::default());
        ch(&mut app, ',');
        let all = |s: Status| Assistant::ALL.iter().map(|a| (*a, s.clone())).collect::<Vec<_>>();
        app.settings_outcome(Outcome::Assistants(all(Status::NotConnected)));
        asked.borrow_mut().clear();
        select(&mut app, Item::Assistant(Assistant::Codex));
        key(&mut app, KeyCode::Enter);
        assert_eq!(*asked.borrow(), [Request::Connect(Assistant::Codex)]);
        assert_eq!(app.settings_value(Item::Assistant(Assistant::Codex)).0, "Connecting...");
        key(&mut app, KeyCode::Enter);
        assert_eq!(asked.borrow().len(), 1, "not twice while it works");
        let mut statuses = all(Status::NotConnected);
        statuses[1].1 = Status::Connected;
        app.settings_outcome(Outcome::Changed { assistant: Assistant::Codex, said: Ok("Codex: prestissimo is registered".into()), statuses });
        assert_eq!(app.settings_value(Item::Assistant(Assistant::Codex)), ("Connected".to_string(), Tone::Good));
        assert_eq!(app.status(), Some("Codex: prestissimo is registered"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(asked.borrow().last(), Some(&Request::Disconnect(Assistant::Codex)));
        // A failure says which assistant and why.
        app.settings_outcome(Outcome::Changed { assistant: Assistant::Codex, said: Err("config.toml is not UTF-8".into()), statuses: Vec::new() });
        assert_eq!(app.status(), Some("Codex: config.toml is not UTF-8"));
        // claude.ai is set up in a terminal: Enter copies the command; unlinking is asked first.
        asked.borrow_mut().clear();
        select(&mut app, Item::Assistant(Assistant::ClaudeWeb));
        key(&mut app, KeyCode::Enter);
        assert!(matches!(&asked.borrow()[0], Request::Copy { text, .. } if text == WEB_COMMAND));
        app.settings_outcome(Outcome::Assistants(vec![(Assistant::ClaudeWeb, Status::Connected)]));
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.settings.confirm, Some(Confirm::Unlink(Assistant::ClaudeWeb)));
        ch(&mut app, 'y');
        assert_eq!(asked.borrow().last(), Some(&Request::Disconnect(Assistant::ClaudeWeb)));
    }

    #[test]
    fn sync_now_and_auto_sync_use_the_resync_and_the_timer() {
        let mut app = app();
        let syncs = Rc::new(RefCell::new(0));
        let schedules: Rc<RefCell<Vec<Schedule>>> = Rc::default();
        let (s, t) = (syncs.clone(), schedules.clone());
        app.set_settings_sync(
            move || {
                *s.borrow_mut() += 1;
                true
            },
            move |x| t.borrow_mut().push(x),
            false,
        );
        assert_eq!(*schedules.borrow(), [Schedule { last: None, every: AutoSync::Off }], "told at once");
        select(&mut app, Item::AutoSync);
        key(&mut app, KeyCode::Right);
        assert_eq!(schedules.borrow().last().unwrap().every, AutoSync::Hour);
        select(&mut app, Item::SyncNow);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert_eq!(*syncs.borrow(), 1, "not again while it syncs");
        assert_eq!(app.settings_value(Item::SyncNow).0, "Syncing...");
        let last = schedules.borrow().last().unwrap().last.unwrap();
        assert!(last.abs_diff(now_unix()) < 5, "the timer counts from the sync's start");
        // A sync that never reported back (it failed offline) holds Sync now back only so long.
        app.settings.sync_started = Some(now_unix() - SYNC_PATIENCE.as_secs() - 1);
        assert_eq!(app.settings_value(Item::SyncNow).1, Tone::Action);
        key(&mut app, KeyCode::Enter);
        assert_eq!(*syncs.borrow(), 2);
        app.library_synced();
        assert!(!app.settings.library.syncing);
        assert_eq!(app.settings_value(Item::SongCount).0, "12");
        // A sync that failed (not signed in, say) says why and frees Sync now at once.
        let (n, inbox) = inbox();
        app.set_inbox(inbox);
        key(&mut app, KeyCode::Enter);
        assert_eq!(*syncs.borrow(), 3);
        assert!(app.settings.library.syncing);
        n.send(Update::SyncFailed("Library sync failed: not signed in to Apple Music (Settings: Sign in again)".into()));
        app.poll_inbox();
        assert!(!app.settings.library.syncing);
        assert!(app.status().unwrap().contains("not signed in"));
        assert_eq!(app.settings_value(Item::SyncNow).1, Tone::Action);
        // Started with a sync at launch: counted from then.
        let mut app = app_with(Saved::default());
        let first: Rc<RefCell<Vec<Schedule>>> = Rc::default();
        let f = first.clone();
        app.set_settings_sync(|| true, move |x| f.borrow_mut().push(x), true);
        assert!(first.borrow()[0].last.is_some());
        // Nothing to ask (the library's background work is gone): it says so, and is not syncing.
        let mut gone = app_with(Saved::default());
        gone.set_settings_sync(|| false, |_| {}, false);
        select(&mut gone, Item::SyncNow);
        key(&mut gone, KeyCode::Enter);
        assert!(!gone.settings.library.syncing);
        assert!(gone.status().unwrap().starts_with("Syncing is not available"), "{:?}", gone.status());
    }

    #[test]
    fn signing_out_makes_every_worker_make_its_apple_music_client_afresh() {
        let before = crate::signin::generation();
        // A worker's client, kept from before the sign-out.
        let mut kept: crate::signin::Kept<&str> = crate::signin::Kept::default();
        let (old, stamp) = kept.take_or(|| Ok::<_, ()>("the old account's client")).unwrap();
        kept.keep(old, stamp);
        let mut jobs = FakeJobs { log: Arc::default() };
        assert_eq!(answer(&mut jobs, Request::SignOut), Outcome::SignedOut(Ok("Signed out".into())));
        assert!(crate::signin::generation() > before, "the sign-in changed");
        let (client, _) = kept.take_or(|| Ok::<_, ()>("a fresh client")).unwrap();
        assert_eq!(client, "a fresh client", "the next request reads the token afresh");
    }

    #[test]
    fn keys_that_act_on_the_view_under_settings_do_nothing_there() {
        let mut app = app();
        let requests: Rc<RefCell<Vec<crate::actions::Request>>> = Rc::default();
        let log = requests.clone();
        let (_keep, outcomes) = mpsc::channel();
        app.set_actions(move |r| log.borrow_mut().push(r), outcomes);
        // An Apple Music artist's page with Settings over it: F favourites nobody, and P, S, a,
        // A, x and . do nothing either.
        app.open_page("artist:42");
        ch(&mut app, ',');
        assert!(app.settings_open());
        let queue = app.queue().len();
        for c in ['F', 'P', 'S', 'a', 'A', 'x', '.'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), if c.is_ascii_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE }));
            app.prepare();
        }
        assert!(app.settings_open());
        assert!(requests.borrow().is_empty(), "nothing went to Apple Music: {:?}", requests.borrow());
        assert_eq!(app.queue().len(), queue);
        assert!(!app.actions_open());
        // Back on the page, F is the artist's Favourite again.
        key(&mut app, KeyCode::Esc);
        app.handle_key(KeyEvent::new(KeyCode::Char('F'), KeyModifiers::SHIFT));
        assert!(requests.borrow().iter().any(|r| matches!(r, crate::actions::Request::Rate { .. })), "{:?}", requests.borrow());
    }

    #[test]
    fn auto_sync_is_due_from_the_last_sync_and_the_interval() {
        let h = 3600;
        assert_eq!(due_in(Some(1000), AutoSync::Off, 5000), None, "off: never");
        assert_eq!(due_in(None, AutoSync::Hour, 5000), Some(Duration::ZERO), "never synced: now");
        assert_eq!(due_in(Some(10 * h), AutoSync::Hour, 10 * h + 600), Some(Duration::from_secs(h - 600)));
        assert_eq!(due_in(Some(10 * h), AutoSync::SixHours, 10 * h + 600), Some(Duration::from_secs(6 * h - 600)));
        assert_eq!(due_in(Some(10 * h), AutoSync::Day, 40 * h), Some(Duration::ZERO), "overdue: now");
        assert_eq!(due_in(Some(50 * h), AutoSync::Day, 10 * h), Some(Duration::from_secs(24 * h)), "a clock that went back waits one interval");
        assert_eq!(within(Duration::from_secs(5)), "within a minute");
        assert_eq!(within(Duration::from_secs(3 * h + 100)), "in about 3 hours");
        assert_eq!(ago(30), "just now");
        assert_eq!(ago(61), "1 minute ago");
        assert_eq!(ago(2 * 86_400 + 5), "2 days ago");
        assert_eq!(iso8601_to_unix("2026-12-12T00:00:00Z"), Some(1_797_033_600));
        assert_eq!(iso8601_to_unix("2026-13-12T00:00:00Z"), None);
        assert_eq!(synced_text(Some("2026-12-12T00:00:00Z"), 1_797_033_600 + 7200), "2026-12-12 00:00 UTC (2 hours ago)");
        assert_eq!(synced_text(None, 0), "Never");
        assert_eq!(grouped(50_000), "50,000");
    }

    #[test]
    fn the_auto_sync_timer_sleeps_until_due_then_asks_for_one_sync() {
        static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100_000);
        fn clock() -> u64 {
            NOW.load(std::sync::atomic::Ordering::SeqCst)
        }
        let (tx, rx) = mpsc::channel::<()>();
        let tx = Mutex::new(tx);
        let timer = start_auto_sync_with(move || tx.lock().unwrap().send(()).unwrap(), clock);
        let wait = Duration::from_millis(150);
        // Off: nothing.
        timer.send(Schedule { last: Some(0), every: AutoSync::Off }).unwrap();
        assert!(rx.recv_timeout(wait).is_err());
        // Synced just now, every hour: not yet.
        timer.send(Schedule { last: Some(clock()), every: AutoSync::Hour }).unwrap();
        assert!(rx.recv_timeout(wait).is_err());
        // Overdue: one sync at once, then asleep (counted from then) until told again.
        timer.send(Schedule { last: Some(clock() - 7200), every: AutoSync::Hour }).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(rx.recv_timeout(wait).is_err(), "one sync, not a stream of them");
        // The app lets go: the thread ends.
        drop(timer);
    }

    #[test]
    fn the_update_check_reads_githubs_answers() {
        let body = |tag: &str| format!(r#"{{"tag_name": "{tag}", "name": "Prestissimo {tag}", "html_url": "https://example.invalid/r"}}"#);
        assert_eq!(update_verdict(200, &body("v0.3.0"), "0.2.0"), UpdateCheck::Newer("0.3.0".into()));
        assert_eq!(update_verdict(200, &body("v0.2.0"), "0.2.0"), UpdateCheck::Same);
        assert_eq!(update_verdict(200, &body("0.1.9"), "0.2.0"), UpdateCheck::Older("0.1.9".into()));
        assert_eq!(update_verdict(200, &body("v0.10.0"), "0.9.5"), UpdateCheck::Newer("0.10.0".into()), "numbers, not text");
        assert_eq!(update_verdict(200, &body("v0.3.0-beta.1"), "0.3.0"), UpdateCheck::Older("0.3.0-beta.1".into()));
        assert_eq!(update_verdict(200, &body("v1"), "0.9.0"), UpdateCheck::Newer("1".into()));
        // Garbage, in every form: a failure that says so, never a panic or a wrong answer.
        assert!(matches!(update_verdict(200, "not json", "0.2.0"), UpdateCheck::Failed(_)));
        assert!(matches!(update_verdict(200, "{}", "0.2.0"), UpdateCheck::Failed(_)));
        assert!(matches!(update_verdict(200, r#"{"tag_name": 3}"#, "0.2.0"), UpdateCheck::Failed(_)));
        assert!(matches!(update_verdict(200, &body("latest"), "0.2.0"), UpdateCheck::Failed(_)));
        assert!(matches!(update_verdict(200, &body("v1.2.3.4"), "0.2.0"), UpdateCheck::Failed(_)));
        assert!(matches!(update_verdict(500, "", "0.2.0"), UpdateCheck::Failed(m) if m.contains("500")));
        assert!(matches!(update_verdict(403, "rate limited", "0.2.0"), UpdateCheck::Failed(m) if m.contains("try again")));
        assert_eq!(update_verdict(404, "{}", "0.2.0"), UpdateCheck::NoRelease);
        assert_eq!(Version::parse(VERSION).map(|_| ()), Some(()), "this build's own version reads");
    }

    #[test]
    fn about_checks_for_updates_once_by_itself_and_again_when_asked() {
        let (mut app, asked) = with_worker(Saved::default());
        select(&mut app, Item::OpenOn);
        assert!(!asked.borrow().contains(&Request::CheckUpdate), "not before About");
        key(&mut app, KeyCode::Down);
        assert_eq!(selected(&app), Some(Item::CheckUpdates));
        assert_eq!(asked.borrow().iter().filter(|r| **r == Request::CheckUpdate).count(), 1, "reaching About checks");
        app.settings_outcome(Outcome::Update(UpdateCheck::Same));
        assert_eq!(app.status(), None, "a check nobody asked for stays off the status line");
        assert_eq!(app.settings_value(Item::CheckUpdates), ("Up to date".to_string(), Tone::Good));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Up);
        assert_eq!(asked.borrow().iter().filter(|r| **r == Request::CheckUpdate).count(), 1, "once");
        key(&mut app, KeyCode::Enter);
        assert_eq!(asked.borrow().iter().filter(|r| **r == Request::CheckUpdate).count(), 2, "Enter checks again");
        app.settings_outcome(Outcome::Update(UpdateCheck::Newer("0.3.0".into())));
        assert!(app.status().unwrap().starts_with("Version 0.3.0 is out"));
        assert_eq!(app.settings_value(Item::CheckUpdates).0, "Version 0.3.0 is out");
        select(&mut app, Item::CopyUpdateCommand);
        key(&mut app, KeyCode::Enter);
        assert!(matches!(asked.borrow().last(), Some(Request::Copy { text, .. }) if text == UPDATE_COMMAND));
        select(&mut app, Item::Help);
        key(&mut app, KeyCode::Enter);
        assert!(matches!(asked.borrow().last(), Some(Request::Open { target, .. }) if target == HELP_URL));
        select(&mut app, Item::ChooseOutput);
        key(&mut app, KeyCode::Enter);
        assert!(matches!(asked.borrow().last(), Some(Request::Open { target, .. }) if target == APP_VOLUME_SETTINGS));
        select(&mut app, Item::SoundSettings);
        key(&mut app, KeyCode::Enter);
        assert!(matches!(asked.borrow().last(), Some(Request::Open { target, .. }) if target == SOUND_SETTINGS));
    }

    #[test]
    fn the_keys_overlay_opens_from_anywhere_scrolls_and_closes() {
        let mut app = app();
        app.resize(120, 20); // 13 list rows: the keys need scrolling
        ch(&mut app, '?');
        assert!(app.keys_open());
        let text = screen(&app, 120, 20).join("\n");
        assert!(text.contains("Keys") && text.contains("Anywhere") && text.contains("pause or play"), "{text}");
        key(&mut app, KeyCode::End);
        let end = app.settings.keys.unwrap();
        assert_eq!(end, KEYS.len() - app.rows());
        let text = screen(&app, 120, 20).join("\n");
        assert!(text.contains("work too, also while a game has focus"), "the last line shows at the end: {text}");
        key(&mut app, KeyCode::Down);
        assert_eq!(app.settings.keys, Some(end), "never past the end");
        key(&mut app, KeyCode::PageUp);
        key(&mut app, KeyCode::Home);
        assert_eq!(app.settings.keys, Some(0));
        // It takes every key: q closes it rather than quitting.
        ch(&mut app, 'q');
        assert!(!app.keys_open() && !app.should_quit());
        // While typing, ? is text and Alt+? shows the keys.
        ch(&mut app, '/');
        ch(&mut app, '?');
        assert_eq!(app.search_query(), "?");
        alt(&mut app, '?');
        assert!(app.keys_open());
        key(&mut app, KeyCode::Esc);
        assert!(!app.keys_open() && app.search_focused(), "the box keeps the focus");
        key(&mut app, KeyCode::Esc);
        // From Settings, the Keys item opens it too.
        select(&mut app, Item::Keys);
        key(&mut app, KeyCode::Enter);
        assert!(app.keys_open());
        // Every key the README names is listed.
        let listed: String = KEYS.iter().map(|(k, w)| format!("{k} {w}\n")).collect();
        for k in ["/", "Space", "n  p", "+  -", "a  A", "P  S", "F", "r", "o", "l", ".", "m", "b", "Tab", ",", "?", "x  Delete"] {
            assert!(KEYS.iter().any(|(key, _)| *key == k), "{k} is listed:\n{listed}");
        }
        // The search box's keys say what the README says: Tab leaves the box (a pasted one is a
        // space), Enter acts on the row and leaves it.
        let readme = include_str!("../../../README.md").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(readme.contains("in the search box `Tab` leaves the box"), "the README's Tab");
        assert!(readme.contains("a Tab inside pasted text stays a space"), "the README's pasted Tab");
        let in_box = |k: &str| {
            let from = KEYS.iter().position(|(key, what)| key.is_empty() && *what == "The search box").expect("the search box's keys");
            KEYS[from + 1..].iter().take_while(|(key, _)| !key.is_empty()).find(|(key, _)| key.split("  ").any(|x| x == k)).map(|(_, w)| *w)
        };
        assert!(in_box("Tab").is_some_and(|w| w.contains("leave the box") && w.contains("pasted Tab stays a space")), "{listed}");
        assert!(in_box("Shift+Tab").is_some_and(|w| w.contains("leave the box")), "{listed}");
        assert!(KEYS.iter().any(|(k, w)| *k == "Enter" && w.contains("leave the box")), "{listed}");
        assert!(KEYS.iter().all(|(_, w)| *w != "a space"), "Tab is no longer a space: {listed}");
    }

    #[test]
    fn the_sidebar_opens_settings_and_marks_it() {
        let mut app = app();
        assert!(app.sidebar_shown());
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::End);
        assert_eq!(app.sidebar.entry(app.sidebar.cursor.selected), Some(crate::sidebar::Entry::Settings));
        key(&mut app, KeyCode::Enter);
        assert!(app.settings_open() && !app.sidebar.focused);
        assert_eq!(app.sidebar_current(), app.sidebar.settings_row(), "the sidebar marks Settings");
        // From the sidebar, another place leaves Settings.
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Home);
        key(&mut app, KeyCode::Enter);
        assert!(!app.settings_open());
        assert_eq!(app.view(), View::Home);
    }

    #[test]
    fn settings_draws_at_100_and_80_columns() {
        for (w, sidebar) in [(100u16, true), (80, false)] {
            let (mut app, _) = with_worker(Saved::default());
            app.resize(w, 50);
            ch(&mut app, ',');
            app.settings_outcome(Outcome::Account { signed_in: true, storefront: Some(Ok(("au".into(), "Australia".into()))) });
            app.settings.library.last_synced = Some("2026-12-12T00:00:00Z".into());
            let lines = screen(&app, w, 50);
            let text = lines.join("\n");
            for want in ["Settings", "Account", "Signed in", "AU · Australia", "Playback", "Hide explicit songs", "Windows default output", "Library", "2026-12-12 00:00 UTC", "AI assistants", "Claude Code", "claude.ai", "Interface", "Open on", "About and help", VERSION] {
                assert!(text.contains(want), "{want} at {w} columns:\n{text}");
            }
            // The sidebar shows only at 100 columns, with Settings at its bottom.
            assert_eq!(lines.iter().any(|l| l.starts_with("  Home")), sidebar, "{text}");
            assert_eq!(lines.iter().any(|l| l.starts_with("  Settings")), sidebar, "{text}");
            // The selected item is marked, the help bar says Settings' keys, nothing runs over.
            assert!(lines.iter().any(|l| l.contains("› Sign in again")), "{text}");
            assert!(text.contains("esc back"), "{text}");
            for l in &lines {
                assert_eq!(l.chars().count(), w as usize);
            }
            // The last items are reached by scrolling, and the line under the page explains.
            key(&mut app, KeyCode::End);
            let text = screen(&app, w, 50).join("\n");
            assert!(text.contains("Help") && text.contains("Opens Prestissimo's README in your browser"), "{text}");
        }
        // A short window still draws, scrolled to the selection.
        let mut app = app();
        app.resize(80, 12);
        select(&mut app, Item::HideExplicit);
        let text = screen(&app, 80, 12).join("\n");
        assert!(text.contains("Hide explicit songs"), "{text}");
    }

    struct FakeJobs {
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Jobs for FakeJobs {
        fn account(&mut self) -> (bool, Option<Result<(String, String), String>>) {
            (true, Some(Ok(("us".into(), "United States".into()))))
        }
        fn assistants(&mut self) -> Vec<(Assistant, Status)> {
            vec![(Assistant::Codex, Status::Connected)]
        }
        fn connect(&mut self, a: Assistant) -> Result<String, String> {
            self.log.lock().unwrap().push(format!("connect {a:?}"));
            Ok(format!("{}: connected", a.name()))
        }
        fn disconnect(&mut self, _a: Assistant) -> Result<String, String> {
            panic!("a bug in a job");
        }
        fn sign_out(&mut self) -> Result<String, String> {
            Ok("Signed out".into())
        }
        fn latest_release(&mut self) -> Result<(u16, String), String> {
            Ok((200, r#"{"tag_name": "v99.0.0"}"#.into()))
        }
        fn copy(&mut self, text: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("copy {text}"));
            Ok(())
        }
        fn open(&mut self, _target: &str) -> Result<(), String> {
            Err("no shell here".into())
        }
    }

    #[test]
    fn the_worker_answers_through_the_inbox_and_survives_a_failing_job() {
        let (n, inbox) = inbox();
        let log = Arc::new(Mutex::new(Vec::new()));
        let worker = start_with(FakeJobs { log: log.clone() }, n);
        let requests = [
            Request::Account,
            Request::Connect(Assistant::Codex),
            Request::Disconnect(Assistant::Codex),
            Request::CheckUpdate,
            Request::Copy { text: "x".into(), said: "copied".into() },
            Request::Open { target: "ms-settings:sound".into(), said: "open".into() },
            Request::SignOut,
        ];
        for r in requests.iter().cloned() {
            worker.send(r).unwrap();
        }
        let mut got = Vec::new();
        let t = Instant::now();
        while got.len() < requests.len() && t.elapsed() < Duration::from_secs(5) {
            match inbox.try_recv() {
                Some(Update::Settings(o)) => got.push(o),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        assert_eq!(got.len(), requests.len(), "{got:?}");
        assert_eq!(got[0], Outcome::Account { signed_in: true, storefront: Some(Ok(("us".into(), "United States".into()))) });
        assert!(matches!(&got[1], Outcome::Changed { said: Ok(m), statuses, .. } if m == "Codex: connected" && statuses.len() == 1));
        assert!(matches!(&got[2], Outcome::Changed { said: Err(_), .. }), "a panicking job still answers");
        assert_eq!(got[3], Outcome::Update(UpdateCheck::Newer("99.0.0".into())));
        assert_eq!(got[4], Outcome::Done(Ok("copied".into())));
        assert!(matches!(&got[5], Outcome::Done(Err(m)) if m.contains("no shell here")));
        assert_eq!(got[6], Outcome::SignedOut(Ok("Signed out".into())));
        assert_eq!(*log.lock().unwrap(), ["connect Codex", "copy x"]);
    }
}
