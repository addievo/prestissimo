//! `am`: the amtui terminal player.
//!
//! Startup touches no network: the local library opens (about 2 ms) and the first frame draws.
//! One background thread then connects to Apple Music, syncs the library when it is empty or
//! more than an hour old (progress in the status line), and serves lyrics requests on a thread
//! of its own. The playback engine starts on the first Play. `AM_DEMO=1` runs a generated
//! 50,000-song demo library instead.

use am_tui::{inbox, App, Notifier, ProcessEngine, Update};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Songs in the demo library.
const DEMO_SONGS: usize = 50_000;
/// A library synced more recently than this is not synced again at launch.
const RESYNC_AFTER: Duration = Duration::from_secs(60 * 60);

fn main() -> anyhow::Result<()> {
    let engine = ProcessEngine::new()?;
    let demo = cfg!(feature = "demo") || std::env::var_os("AM_DEMO").is_some_and(|v| v == "1");
    if demo {
        return am_tui::run(am_tui::FakeCatalog::demo(DEMO_SONGS), engine);
    }

    let state_path = am_tui::state::state_path();
    let lib_path = am_library::default_path();
    let library = am_library::open(&lib_path)?;
    let empty = library.song_count().unwrap_or(0) == 0;
    let stale = library
        .last_synced()
        .ok()
        .flatten()
        .and_then(|t| iso8601_to_unix(&t))
        .is_none_or(|t| now_unix().saturating_sub(t) > RESYNC_AFTER.as_secs());

    let (notifier, inbox) = inbox();
    let mut app = App::new(library, engine, am_tui::state::load(&state_path));
    app.set_inbox(inbox);
    // Warm the engine right away, silently: Windows' protected playback path takes seconds to
    // warm up the first time, and this pays that before the first Play instead of on it.
    app.enable_auto_warm();
    // Prepare the song under the cursor too (after a short dwell, engine side), so Enter on it
    // starts like a skip to the next track.
    app.enable_highlight_prefetch();
    if empty {
        app.set_status("Syncing your Apple Music library...");
    }
    let lyrics = start_background(notifier, lib_path, empty || stale);
    app.set_lyrics_fetcher(move |id| {
        let _ = lyrics.send(id);
    });
    am_tui::run_app(app, &state_path)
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
