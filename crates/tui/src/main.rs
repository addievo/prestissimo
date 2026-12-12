//! `prestissimo`: the prestissimo terminal player.
//!
//! Startup touches no network: the local library opens (about 2 ms) and the first frame draws.
//! One background thread then connects to Apple Music, syncs the library when it is empty or
//! more than an hour old (progress in the status line), and serves lyrics requests on a thread
//! of its own. The playback engine starts on the first Play. `PRESTISSIMO_DEMO=1` runs a generated
//! 50,000-song demo library instead.
//!
//! Either way the player serves remote control (prestissimo-mcp) on its control pipe; when another player
//! already holds the pipe, the TUI says so on its status line and runs without it.
//!
//! `prestissimo --headless` is the same player without the terminal, started by prestissimo-mcp when no player is
//! running: remote control is all it has, so a taken pipe is fatal there. It exits after 15
//! minutes with nothing playing and no request. Its failures go to
//! `%LOCALAPPDATA%\prestissimo\headless.log`, since nobody sees its stderr.

use prestissimo_tui::signin::{Finished, Kept, Trigger};
use prestissimo_tui::{inbox, App, Catalog, EngineLink, Notifier, ProcessEngine, Update};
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
        return prestissimo_tui::setup::run(&args);
    }
    if args.first().map(String::as_str) == Some("signin") {
        // Apple's sign-in window alone, started by the player when it is not signed in.
        std::process::exit(prestissimo_tui::signin::signin_command(&args[1..]));
    }
    let headless = args.iter().any(|a| a == "--headless");
    // A double-click from Explorer lands in a bare console: Prestissimo belongs in Windows Terminal.
    if !headless && prestissimo_tui::launch::hand_over_to_windows_terminal(&args) {
        return Ok(());
    }
    let result = run(headless);
    if let (true, Err(e)) = (headless, &result) {
        let log = prestissimo_tui::state::local_dir().join("headless.log");
        if let Some(dir) = log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        prestissimo_tui::engine::log_line(&log, &format!("{} prestissimo --headless (pid {}) failed: {e:#}", now_unix(), std::process::id()));
    }
    result
}

fn run(headless: bool) -> anyhow::Result<()> {
    let (notifier, inbox) = inbox();
    // Remote control first: a headless player that cannot have it stops before starting anything.
    // Requests that arrive before the loop runs wait in the inbox.
    let remote_off = match prestissimo_tui::control::serve(notifier.clone()) {
        Ok(()) => None,
        Err(e) if headless => return Err(e),
        Err(e) => Some(format!("Remote control is off: {e:#}")),
    };
    // Media keys and the Windows media overlay, in both modes: headless (started by prestissimo-mcp) has no
    // terminal, so the keyboard's play/pause and next keys are the only local control there. The
    // loops start them with the first song, not now: a prestissimo media session with nothing in it
    // could take the play/pause key from the app the user paused (prestissimo-mcp starts a headless
    // player to answer a player request such as what is playing or the queue, with nothing
    // playing). The TUI shows a failure on its status line: a failed start, or SMTC not coming
    // up on the media keys thread afterwards. Nobody reads a headless one, so headless both go
    // to headless.log.
    let media_keys = if headless {
        prestissimo_tui::media_keys::LazyMediaKeys::logging(notifier.clone(), log_headless)
    } else {
        prestissimo_tui::media_keys::LazyMediaKeys::on(notifier.clone())
    };
    let engine = ProcessEngine::new()?;
    let state_path = prestissimo_tui::state::state_path();
    let demo = cfg!(feature = "demo") || std::env::var_os("PRESTISSIMO_DEMO").is_some_and(|v| v == "1");
    if demo {
        // The demo has no Apple Music, so no Home: it starts on its songs.
        let saved = prestissimo_tui::Saved { view: prestissimo_tui::View::Songs, ..start_state(&state_path) };
        let mut app = App::new(prestissimo_tui::FakeCatalog::demo(DEMO_SONGS), engine, saved);
        app.set_inbox(inbox);
        return launch(app, &state_path, headless, remote_off, media_keys);
    }

    let lib_path = prestissimo_library::default_path();
    let library = prestissimo_library::open(&lib_path)?;
    let empty = library.song_count().unwrap_or(0) == 0;
    let stale = library
        .last_synced()
        .ok()
        .flatten()
        .and_then(|t| iso8601_to_unix(&t))
        .is_none_or(|t| now_unix().saturating_sub(t) > RESYNC_AFTER.as_secs());

    let saved = start_state(&state_path);
    let mut app = App::new(library, engine, saved);
    app.set_inbox(inbox);
    // Warm the engine right away, silently: Windows' protected playback path takes seconds to
    // warm up the first time, and this pays that before the first Play instead of on it (unless
    // Settings turned the warm-up off).
    if saved.warm_up {
        app.enable_auto_warm();
    }
    // Prepare the song under the cursor too (after a short dwell, engine side), so Enter on it
    // starts like a skip to the next track. Headless there is no cursor.
    if !headless {
        app.enable_highlight_prefetch();
    }
    if !headless {
        // Search covers Apple Music's catalogue too, off the UI thread.
        let online = prestissimo_tui::online::start(notifier.clone());
        app.set_catalog_search(move |query| {
            let _ = online.send(query);
        });
        // An Apple Music album opened from search gets its tracks off the UI thread too.
        let albums = prestissimo_tui::online::start_albums(notifier.clone());
        app.set_album_fetcher(move |album_id| {
            let _ = albums.send(album_id);
        });
        // Home, New, Radio, artist and album pages, the library's lists and stations' songs, off
        // the UI thread with an Apple Music client of its own, made on the first page asked for.
        let browse = prestissimo_tui::browse_worker::start(notifier.clone());
        app.set_browse_source(move |request| {
            let _ = browse.send(request);
        });
    }
    {
        // Not signed in, or Apple refused the sign-in: Apple's sign-in window opens by itself.
        let n = notifier.clone();
        app.set_sign_in(move || {
            let n = n.clone();
            prestissimo_tui::signin::request(Trigger::User, move |f| n.send(Update::SignInFinished(f)));
        });
    }
    {
        // Autoplay, in both modes: when the queue is about to run out, songs like its last one
        // are found off the UI thread (no network until the first time that happens).
        let autoplay = prestissimo_tui::autoplay::start(notifier.clone());
        app.set_autoplay_source(move |request| {
            let _ = autoplay.send(request);
        });
    }
    if !headless {
        // The actions menu (`.`): ratings for the Favourite hearts, Favourite, library and
        // playlist edits, credits, links and stations, off the UI thread with an Apple Music
        // client of its own, made the first time it is needed.
        let (actions, outcomes) = prestissimo_tui::actions::start(notifier.clone());
        app.set_actions(
            move |request| {
                let _ = actions.send(request);
            },
            outcomes,
        );
        // Settings (`,`): the account, the AI assistants, the update check, the clipboard and
        // Windows' settings, off the UI thread.
        let settings = prestissimo_tui::settings::start(notifier.clone());
        app.set_settings_worker(move |request| {
            let _ = settings.send(request);
        });
    }
    if empty {
        app.set_status("Syncing your Apple Music library...");
    }
    let (lyrics, resync) = start_background(notifier, lib_path, empty || stale);
    if !headless {
        // Settings' Sync now and Auto sync take the same path; the timer sleeps until a sync is
        // due. Only the player on screen syncs by the clock: a headless one (started by
        // prestissimo-mcp) never syncs the same library beside it.
        let (now, timed) = (resync.clone(), resync.clone());
        let timer = prestissimo_tui::settings::start_auto_sync(move || {
            let _ = timed.send(());
        });
        app.set_settings_sync(
            move || now.send(()).is_ok(),
            move |schedule| {
                let _ = timer.send(schedule);
            },
            empty || stale,
        );
    }
    // An action that changed the library (added or deleted something, edited a playlist) syncs
    // it again in the background, on the same path as the sync at launch.
    app.set_library_sync(move || {
        let _ = resync.send(());
    });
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

/// The saved state the player starts with: the volume, Autoplay, the sidebar and Settings' choices
/// as they were, on the screen Settings' "Open on" names (Home, as the web app starts, unless
/// changed).
fn start_state(path: &Path) -> prestissimo_tui::Saved {
    let saved = prestissimo_tui::state::load(path);
    prestissimo_tui::Saved { view: saved.start_view(), ..saved }
}

/// Runs the built app on the terminal, or headless.
fn launch<C: Catalog, E: EngineLink>(
    mut app: App<C, E>,
    state_path: &Path,
    headless: bool,
    remote_off: Option<String>,
    mut media_keys: prestissimo_tui::media_keys::LazyMediaKeys,
) -> anyhow::Result<()> {
    if headless {
        // Media keys that fail (to start, or SMTC afterwards) are not fatal there: it is logged.
        return prestissimo_tui::headless::run_headless_with(app, Some(state_path), Some(&mut media_keys));
    }
    if let Some(note) = remote_off {
        app.set_status(note);
    }
    // The media keys (once the first song started them) outlive the terminal session and are
    // dropped (taking prestissimo off the overlay) after the terminal is restored.
    prestissimo_tui::run_app_with(app, state_path, Some(&mut media_keys))
}

/// Appends a line about this headless player to `%LOCALAPPDATA%\prestissimo\headless.log`.
fn log_headless(what: &str) {
    let log = prestissimo_tui::state::local_dir().join("headless.log");
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    prestissimo_tui::engine::log_line(&log, &format!("{} prestissimo --headless (pid {}): {what}", now_unix(), std::process::id()));
}

/// Connects to Apple Music off the UI thread; syncs the library when asked (at once when `sync`,
/// and again for each message on the second sender returned, quietly: no progress on the status
/// line); serves lyrics. Returns where lyrics requests and those resyncs go. Asleep on the
/// resync channel when there is nothing to do.
///
/// It stays for the whole session, even when the first connection fails (not signed in and the
/// sign-in window closed, or offline): a later resync (Sync now after Sign in again, say) connects
/// then. Its clients are made afresh once the sign-in changed ([`Kept`]), so a sync after a
/// sign-out never syncs the old account.
fn start_background(n: Notifier, lib_path: PathBuf, sync: bool) -> (mpsc::Sender<String>, mpsc::Sender<()>) {
    let (tx, requests) = mpsc::channel::<String>();
    let (resync, resyncs) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("apple".into())
        .spawn(move || {
            let mut client: Kept<prestissimo_apple::Client> = Kept::default();
            // Not signed in, or Apple refused the sign-in: wait for Apple's sign-in window, then go on.
            let first = loop {
                match client.take_or(prestissimo_apple::Client::new) {
                    Ok(c) => break Some(c),
                    Err(e) if needs_sign_in(&e) => {
                        if !sign_in_and_wait(&n, Trigger::User) {
                            break None;
                        }
                    }
                    Err(e) => {
                        n.send(Update::Status(format!("Apple Music unavailable: {e:#}")));
                        break None;
                    }
                }
            };
            {
                let mut lyrics_client: Kept<prestissimo_apple::Client> = Kept::default();
                if let Some((c, stamp)) = &first {
                    lyrics_client.keep(c.clone(), *stamp);
                }
                let n = n.clone();
                let _ = std::thread::Builder::new().name("lyrics".into()).spawn(move || {
                    for id in requests {
                        let lines = lyrics(&mut lyrics_client, &id).unwrap_or_default();
                        n.send(Update::Lyrics { catalog_id: id, lines });
                    }
                });
            }
            if let Some((c, stamp)) = first {
                client.keep(c, stamp);
                if sync {
                    sync_library(&n, &lib_path, &mut client, true);
                }
            }
            // An action changed the library, or Settings asked: synced again. Requests that piled
            // up during a sync count once.
            for () in resyncs.iter() {
                while resyncs.try_recv().is_ok() {}
                sync_library(&n, &lib_path, &mut client, false);
            }
        })
        .expect("spawning the background thread");
    (tx, resync)
}

/// A song's lyrics with the kept client (made afresh after a sign-in change). A refused sign-in
/// renewed meanwhile: a fresh client reads the new token and asks once more.
fn lyrics(kept: &mut Kept<prestissimo_apple::Client>, id: &str) -> anyhow::Result<Vec<prestissimo_apple::LyricLine>> {
    let (client, stamp) = kept.take_or(prestissimo_apple::Client::new)?;
    let (client, stamp, lines) = match client.lyrics(id) {
        Err(e) if needs_sign_in(&e) => {
            let (client, stamp) = kept.take_or(prestissimo_apple::Client::new)?;
            let lines = client.lyrics(id);
            (client, stamp, lines)
        }
        lines => (client, stamp, lines),
    };
    kept.keep(client, stamp);
    lines
}

/// Why a sync could not start: no saved sign-in (or Apple refused it), or another failure.
fn sync_failure(e: &anyhow::Error) -> String {
    if needs_sign_in(e) {
        "Library sync failed: not signed in to Apple Music (Settings: Sign in again)".into()
    } else {
        format!("Library sync failed: {e:#}")
    }
}

/// One library sync with the kept client (made afresh after a sign-in change, and again should
/// Apple refuse the sign-in and the user sign in again). `progress` shows its stages on the status
/// line; either way the app hears when it is done and reloads its lists, or hears why it failed.
fn sync_library(n: &Notifier, lib_path: &Path, kept: &mut Kept<prestissimo_apple::Client>, progress: bool) {
    let (client, stamp) = match kept.take_or(prestissimo_apple::Client::new) {
        Ok(c) => c,
        Err(e) => {
            n.send(Update::SyncFailed(sync_failure(&e)));
            return;
        }
    };
    let mut lib = match prestissimo_library::open(lib_path) {
        Ok(l) => l,
        Err(e) => {
            kept.keep(client, stamp);
            n.send(Update::SyncFailed(format!("Library sync failed: {e:#}")));
            return;
        }
    };
    let mut last = Instant::now() - Duration::from_secs(1);
    let result = lib.sync(&client, &mut |p| {
        // Throttled: the status line changes at most four times a second.
        if progress && last.elapsed() >= Duration::from_millis(250) {
            let total = p.total.map(|t| format!(" of {t}")).unwrap_or_default();
            n.send(Update::Status(format!("Syncing library: {} {}{total}", p.stage, p.done)));
            last = Instant::now();
        }
    });
    match result {
        Ok(s) => {
            kept.keep(client, stamp);
            n.send(Update::LibraryChanged(format!(
                "Library synced: {} songs, {} albums, {} playlists in {:.1} s",
                s.songs,
                s.albums,
                s.playlists,
                s.millis as f64 / 1000.0
            )))
        }
        Err(e) if needs_sign_in(&e) => {
            // Apple refused the sign-in during the sync: sign in, then sync once more with a
            // client made from the new token (the refused one is dropped).
            drop(client);
            if sign_in_and_wait(n, Trigger::Background) {
                let retried = kept.take_or(prestissimo_apple::Client::new).and_then(|(c, stamp)| {
                    let s = lib.sync(&c, &mut |_| {})?;
                    Ok((c, stamp, s))
                });
                match retried {
                    Ok((c, stamp, s)) => {
                        kept.keep(c, stamp);
                        n.send(Update::LibraryChanged(format!("Library synced: {} songs", s.songs)))
                    }
                    Err(e) => n.send(Update::SyncFailed(format!("Library sync failed: {e:#}"))),
                }
            } else {
                n.send(Update::SyncFailed(sync_failure(&e)));
            }
        }
        Err(e) => {
            kept.keep(client, stamp);
            n.send(Update::SyncFailed(format!("Library sync failed: {e:#}")));
        }
    }
}

/// Whether an Apple Music failure means "sign in": no token at all, or Apple refused it (HTTP 401
/// or 403, as prestissimo-apple words its errors).
fn needs_sign_in(e: &anyhow::Error) -> bool {
    if !prestissimo_apple::has_user_token() {
        return true;
    }
    let text = format!("{e:#}");
    text.contains("HTTP 401") || text.contains("HTTP 403")
}

/// Opens Apple's sign-in window (or waits for the one already open) and blocks this background
/// thread until it closes; the app hears the outcome too. True when signed in.
fn sign_in_and_wait(n: &Notifier, trigger: Trigger) -> bool {
    let (tx, rx) = mpsc::channel();
    prestissimo_tui::signin::request(trigger, move |f| {
        let _ = tx.send(f);
    });
    let finished = rx.recv().unwrap_or(Finished::Failed("the sign-in window did not answer".into()));
    let signed_in = finished == Finished::SignedIn;
    n.send(Update::SignInFinished(finished));
    signed_in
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
