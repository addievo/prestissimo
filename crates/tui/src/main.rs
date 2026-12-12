//! `am`: the amtui terminal player.
//!
//! Startup touches no network: the local library opens (about 2 ms) and the first frame draws.
//! One background thread then connects to Apple Music, syncs the library when it is empty or
//! more than an hour old (progress in the status line), and serves lyrics requests on a thread
//! of its own. The playback engine starts on the first Play. `AM_DEMO=1` runs a generated
//! 50,000-song demo library instead.
//!
//! Either way the player serves remote control (am-mcp) on its control pipe; when another player
//! already holds the pipe, the TUI says so on its status line and runs without it.
//!
//! `am --headless` is the same player without the terminal, started by am-mcp when no player is
//! running: remote control is all it has, so a taken pipe is fatal there. It exits after 15
//! minutes with nothing playing and no request. Its failures go to
//! `%LOCALAPPDATA%\amtui\headless.log`, since nobody sees its stderr.

use am_tui::{inbox, App, Catalog, EngineLink, Notifier, ProcessEngine, Update};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Songs in the demo library.
const DEMO_SONGS: usize = 50_000;
/// A library synced more recently than this is not synced again at launch.
const RESYNC_AFTER: Duration = Duration::from_secs(60 * 60);

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if matches!(args.first().map(String::as_str), Some("setup" | "connect")) {
        return am_tui::setup::run(&args);
    }
    let headless = args.iter().any(|a| a == "--headless");
    let result = run(headless);
    if let (true, Err(e)) = (headless, &result) {
        let log = am_tui::state::local_dir().join("headless.log");
        if let Some(dir) = log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        am_tui::engine::log_line(&log, &format!("{} am --headless (pid {}) failed: {e:#}", now_unix(), std::process::id()));
    }
    result
}

fn run(headless: bool) -> anyhow::Result<()> {
    let (notifier, inbox) = inbox();
    // Remote control first: a headless player that cannot have it stops before starting anything.
    // Requests that arrive before the loop runs wait in the inbox.
    let remote_off = match am_tui::control::serve(notifier.clone()) {
        Ok(()) => None,
        Err(e) if headless => return Err(e),
        Err(e) => Some(format!("Remote control is off: {e:#}")),
    };
    // Media keys and the Windows media overlay, in both modes: headless (started by am-mcp) has no
    // terminal, so the keyboard's play/pause and next keys are the only local control there. The
    // loops start them with the first song, not now: an amtui media session with nothing in it
    // could take the play/pause key from the app the user paused (am-mcp starts a headless
    // player to answer a player request such as what is playing or the queue, with nothing
    // playing). The TUI shows a failure on its status line: a failed start, or SMTC not coming
    // up on the media keys thread afterwards. Nobody reads a headless one, so headless both go
    // to headless.log.
    let media_keys = if headless {
        am_tui::media_keys::LazyMediaKeys::logging(notifier.clone(), log_headless)
    } else {
        am_tui::media_keys::LazyMediaKeys::on(notifier.clone())
    };
    let engine = ProcessEngine::new()?;
    let state_path = am_tui::state::state_path();
    let demo = cfg!(feature = "demo") || std::env::var_os("AM_DEMO").is_some_and(|v| v == "1");
    if demo {
        let mut app = App::new(am_tui::FakeCatalog::demo(DEMO_SONGS), engine, am_tui::state::load(&state_path));
        app.set_inbox(inbox);
        return launch(app, &state_path, headless, remote_off, media_keys);
    }

    let lib_path = am_library::default_path();
    let library = am_library::open(&lib_path)?;
    let empty = library.song_count().unwrap_or(0) == 0;
    let stale = library
        .last_synced()
        .ok()
        .flatten()
        .and_then(|t| iso8601_to_unix(&t))
        .is_none_or(|t| now_unix().saturating_sub(t) > RESYNC_AFTER.as_secs());

    let mut app = App::new(library, engine, am_tui::state::load(&state_path));
    app.set_inbox(inbox);
    // Warm the engine right away, silently: Windows' protected playback path takes seconds to
    // warm up the first time, and this pays that before the first Play instead of on it.
    app.enable_auto_warm();
    // Prepare the song under the cursor too (after a short dwell, engine side), so Enter on it
    // starts like a skip to the next track. Headless there is no cursor.
    if !headless {
        app.enable_highlight_prefetch();
    }
    if !headless {
        // Search covers Apple Music's catalogue too, off the UI thread.
        let online = am_tui::online::start(notifier.clone());
        app.set_catalog_search(move |query| {
            let _ = online.send(query);
        });
    }
    if empty {
        app.set_status("Syncing your Apple Music library...");
    }
    let lyrics = start_background(notifier, lib_path, empty || stale);
    if headless {
        // No lyrics pane: letting go of the sender ends the lyrics thread.
        drop(lyrics);
    } else {
        app.set_lyrics_fetcher(move |id| {
            let _ = lyrics.send(id);
        });
    }
    launch(app, &state_path, headless, remote_off, media_keys)
}

/// Runs the built app on the terminal, or headless.
fn launch<C: Catalog, E: EngineLink>(
    mut app: App<C, E>,
    state_path: &Path,
    headless: bool,
    remote_off: Option<String>,
    mut media_keys: am_tui::media_keys::LazyMediaKeys,
) -> anyhow::Result<()> {
    if headless {
        // Media keys that fail (to start, or SMTC afterwards) are not fatal there: it is logged.
        return am_tui::headless::run_headless_with(app, Some(state_path), Some(&mut media_keys));
    }
    if let Some(note) = remote_off {
        app.set_status(note);
    }
    // The media keys (once the first song started them) outlive the terminal session and are
    // dropped (taking amtui off the overlay) after the terminal is restored.
    am_tui::run_app_with(app, state_path, Some(&mut media_keys))
}

/// Appends a line about this headless player to `%LOCALAPPDATA%\amtui\headless.log`.
fn log_headless(what: &str) {
    let log = am_tui::state::local_dir().join("headless.log");
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    am_tui::engine::log_line(&log, &format!("{} am --headless (pid {}): {what}", now_unix(), std::process::id()));
}

/// Connects to Apple Music off the UI thread; syncs the library when asked; serves lyrics.
/// Returns where lyrics requests go.
fn start_background(n: Notifier, lib_path: PathBuf, sync: bool) -> mpsc::Sender<String> {
    let (tx, requests) = mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("apple".into())
        .spawn(move || {
            let client = match am_apple::Client::new() {
                Ok(c) => c,
                Err(e) => {
                    n.send(Update::Status(format!("Apple Music unavailable: {e:#}")));
                    return;
                }
            };
            {
                let (client, n) = (client.clone(), n.clone());
                let _ = std::thread::Builder::new().name("lyrics".into()).spawn(move || {
                    for id in requests {
                        let lines = client.lyrics(&id).unwrap_or_default();
                        n.send(Update::Lyrics { catalog_id: id, lines });
                    }
                });
            }
            if !sync {
                return;
            }
            let mut lib = match am_library::open(&lib_path) {
                Ok(l) => l,
                Err(e) => {
                    n.send(Update::Status(format!("Library sync failed: {e:#}")));
                    return;
                }
            };
            let mut last = Instant::now() - Duration::from_secs(1);
            let result = lib.sync(&client, &mut |p| {
                // Throttled: the status line changes at most four times a second.
                if last.elapsed() >= Duration::from_millis(250) {
                    let total = p.total.map(|t| format!(" of {t}")).unwrap_or_default();
                    n.send(Update::Status(format!("Syncing library: {} {}{total}", p.stage, p.done)));
                    last = Instant::now();
                }
            });
            match result {
                Ok(s) => n.send(Update::LibraryChanged(format!(
                    "Library synced: {} songs, {} albums, {} playlists in {:.1} s",
                    s.songs,
                    s.albums,
                    s.playlists,
                    s.millis as f64 / 1000.0
                ))),
                Err(e) => n.send(Update::Status(format!("Library sync failed: {e:#}"))),
            }
        })
        .expect("spawning the background thread");
    tx
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Seconds since the epoch for "YYYY-MM-DDTHH:MM:SS..." (UTC); None when malformed.
fn iso8601_to_unix(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hh * 3600 + mm * 60 + ss).ok()
}

#[cfg(test)]
mod tests {
    use super::iso8601_to_unix;

    #[test]
    fn iso8601_parses_utc_timestamps() {
        assert_eq!(iso8601_to_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso8601_to_unix("2026-12-12T00:00:00Z"), Some(1_797_033_600));
        assert_eq!(iso8601_to_unix("2000-03-01T12:34:56.789Z"), Some(951_914_096));
        assert_eq!(iso8601_to_unix("not a date"), None);
        assert_eq!(iso8601_to_unix("2026-12-12"), None);
    }
}
