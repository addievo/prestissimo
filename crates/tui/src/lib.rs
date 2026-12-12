//! amtui's terminal UI: a native Apple Music player front end (ratatui + crossterm, no browser
//! engine). Playback runs in the `am-engine` child process, driven over [`engine::EngineLink`].
//!
//! The event loop sleeps until something happens: a key, a resize, or an engine event (the
//! engine link wakes it from its reader thread). While a song plays it also ticks at 4 Hz for the
//! progress bar, and a second after the volume or view last changed it wakes once to save them;
//! otherwise, idle, there is no timer at all. It redraws only when the state changed, and draws
//! only the visible rows of any list.

pub mod app;
pub mod catalog;
pub mod control;
pub mod engine;
pub mod headless;
pub mod inbox;
pub mod media_keys;
pub mod online;
pub mod queue;
pub mod rng;
pub mod setup;
pub mod state;
pub mod ui;

pub use app::{App, View};
pub use catalog::{Catalog, FakeCatalog};
pub use engine::{EngineLink, ProcessEngine, RecordingEngine};
pub use inbox::{inbox, Inbox, Notifier, Update};
pub use state::Saved;

use anyhow::Result;
use crossterm::event::Event as TermEvent;
use ratatui::backend::Backend;
use ratatui::Terminal;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The progress-bar tick while playing (4 Hz).
pub const TICK: Duration = Duration::from_millis(250);
/// The saved state (volume, view) is written once it has stopped changing for this long, and on
/// quit: holding `+` writes the file once, not thirty times a second.
pub const SAVE_DELAY: Duration = Duration::from_secs(1);

enum Wake {
    Input(TermEvent),
    InputFailed(std::io::Error),
    Engine,
}

/// Runs the player on this terminal until the user quits, with the saved volume and view from
/// `%APPDATA%\amtui\state.json` (written back once they stop changing, and on quit).
pub fn run<C: Catalog, E: EngineLink>(catalog: C, engine: E) -> Result<()> {
    let path = state::state_path();
    let app = App::new(catalog, engine, state::load(&path));
    run_app(app, &path)
}

/// Runs an already built app (for a startup status message, say); state is saved to `state_path`.
pub fn run_app<C: Catalog, E: EngineLink>(app: App<C, E>, state_path: &Path) -> Result<()> {
    run_app_with(app, state_path, None)
}

/// [`run_app`] that also keeps the Windows media overlay (and so the media keys) in step.
pub fn run_app_with<C: Catalog, E: EngineLink>(
    mut app: App<C, E>,
    state_path: &Path,
    media_keys: Option<&media_keys::MediaKeys>,
) -> Result<()> {
    let (tx, rx) = mpsc::channel::<Wake>();
    // One wake message per burst of engine events: the loop drains them all at once.
    let pending = Arc::new(AtomicBool::new(false));
    let waker: engine::Waker = {
        let (tx, pending) = (tx.clone(), pending.clone());
        Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = tx.send(Wake::Engine);
            }
        })
    };
    if let Some(inbox) = app.inbox_ref() {
        inbox.set_waker(waker.clone());
    }
    let engine_wakes = app.engine_mut().set_waker(waker);
    let mut terminal = ratatui::try_init()?;
    // A paste then arrives as one event (App::handle_paste). The Windows console cannot do this
    // and delivers a paste as key events, which the search box handles as typing.
    let paste = cfg!(not(windows)) && crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste).is_ok();
    let result = (|| -> Result<()> {
        let size = terminal.size()?;
        app.resize(size.width, size.height);
        std::thread::Builder::new().name("input".into()).spawn(move || loop {
            match crossterm::event::read() {
                Ok(ev) => {
                    if tx.send(Wake::Input(ev)).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Wake::InputFailed(e));
                    return;
                }
            }
        })?;
        event_loop(&mut terminal, &mut app, &rx, &pending, engine_wakes, Some(state_path), media_keys).map(|_| ())
    })();
    if paste {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
    }
    ratatui::restore();
    let _ = state::save(state_path, &app.saved());
    result
}

/// What the loop did, for tests: frames drawn, wake-ups, progress ticks, state file writes.
#[derive(Debug, Default, Clone, Copy)]
struct LoopStats {
    frames: u64,
    wakes: u64,
    ticks: u64,
    saves: u64,
}

fn event_loop<B, C, E>(
    terminal: &mut Terminal<B>,
    app: &mut App<C, E>,
    rx: &Receiver<Wake>,
    pending: &AtomicBool,
    engine_wakes: bool,
    state_path: Option<&Path>,
    media_keys: Option<&media_keys::MediaKeys>,
) -> Result<LoopStats>
where
    B: Backend,
    B::Error: std::error::Error + Send + Sync + 'static,
    C: Catalog,
    E: EngineLink,
{
    let mut stats = LoopStats::default();
    // What the state file holds, the state as last seen, and when to write it.
    let mut on_disk = app.saved();
    let mut seen = on_disk;
    let mut save_due: Option<Instant> = None;
    let mut next_tick: Option<Instant> = None;
    loop {
        pending.store(false, Ordering::Release);
        app.poll_engine();
        app.poll_inbox();
        app.prepare();
        if let Some(keys) = media_keys {
            keys.update(app.now_playing().as_ref());
        }
        if app.take_dirty() {
            terminal.draw(|f| ui::render(f, app))?;
            stats.frames += 1;
        }
        if app.should_quit() {
            return Ok(stats);
        }
        if app.has_deferred() {
            // The frame is on screen; finish the rest of the work, then draw again.
            app.run_deferred();
            continue;
        }
        let now_saved = app.saved();
        if now_saved != seen {
            // Every change pushes the write back: it happens once the keys have stopped.
            seen = now_saved;
            save_due = (state_path.is_some() && seen != on_disk).then(|| Instant::now() + SAVE_DELAY);
        }

        // Sleep until input or an engine event; while playing, at most until the next tick, and
        // with a change to save, at most until it is due. A link that cannot wake us is polled at
        // the tick rate while its engine is up. Idle and saved, there is no timer at all.
        let ticking = app.wants_tick() || (!engine_wakes && app.engine_alive());
        let now = Instant::now();
        let tick_due = if ticking { Some(*next_tick.get_or_insert(now + TICK)) } else { None };
        if !ticking {
            next_tick = None;
        }
        let first = match tick_due.into_iter().chain(save_due).min() {
            None => match rx.recv() {
                Ok(w) => Some(w),
                Err(_) => return Ok(stats),
            },
            Some(due) => match rx.recv_timeout(due.saturating_duration_since(now)) {
                Ok(w) => Some(w),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(stats),
            },
        };
        if first.is_none() {
            let now = Instant::now();
            if let Some(due) = tick_due.filter(|&due| now >= due) {
                next_tick = Some((due + TICK).max(now + TICK / 2));
                app.on_tick(now);
                stats.ticks += 1;
            }
            if save_due.is_some_and(|due| now >= due) {
                save_due = None;
                if let Some(path) = state_path {
                    let _ = state::save(path, &seen);
                    stats.saves += 1;
                }
                on_disk = seen;
            }
        }
        stats.wakes += first.is_some() as u64;
        // Everything already queued is handled before the next draw: a paste or a fast typist
        // costs one search and one frame, not one per key.
        for wake in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            match wake {
                Wake::Input(TermEvent::Key(key)) => app.handle_key(key),
                Wake::Input(TermEvent::Paste(text)) => app.handle_paste(&text),
                Wake::Input(TermEvent::Resize(w, h)) => app.resize(w, h),
                Wake::Input(_) | Wake::Engine => {}
                Wake::InputFailed(e) => return Err(e.into()),
            }
            if app.should_quit() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use am_protocol::{Command, Event};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use std::sync::mpsc::Sender;

    fn key(tx: &Sender<Wake>, code: KeyCode) {
        tx.send(Wake::Input(TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)))).unwrap();
    }

    fn setup(songs: usize) -> (App<FakeCatalog, RecordingEngine>, Terminal<TestBackend>) {
        let mut app = App::new(FakeCatalog::demo(songs), RecordingEngine::default(), Saved::default());
        app.resize(200, 60);
        (app, Terminal::new(TestBackend::new(200, 60)).unwrap())
    }

    #[test]
    fn a_burst_of_keys_costs_one_search_and_one_frame_and_idle_costs_nothing() {
        let (mut app, mut term) = setup(50_000);
        let (tx, rx) = mpsc::channel();
        // Largest plausible burst: a 200-character paste typed as keys, already queued.
        let text: String = "midnight river golden heart electric blue ".repeat(5).chars().take(200).collect();
        for c in text.chars() {
            key(&tx, KeyCode::Char(c));
        }
        let quitter = std::thread::spawn(move || {
            // Idle for a while: the loop must sleep, not tick or redraw.
            std::thread::sleep(Duration::from_millis(400));
            key(&tx, KeyCode::Esc);
            key(&tx, KeyCode::Char('q'));
        });
        let t = Instant::now();
        let stats = event_loop(&mut term, &mut app, &rx, &AtomicBool::new(false), true, None, None).unwrap();
        let took = t.elapsed();
        quitter.join().unwrap();
        assert_eq!(app.search_query(), text);
        assert_eq!(app.engine().sent.last(), Some(&Command::Shutdown));
        assert_eq!(stats.ticks, 0, "no timer while nothing plays: {stats:?}");
        assert!(stats.frames <= 4, "first frame, the burst, the quit: {stats:?}");
        assert!(stats.wakes <= 3, "{stats:?}");
        // 400 ms of idling plus the work itself.
        assert!(took < Duration::from_millis(400 + 250), "the loop took {took:?}");
    }

    #[test]
    fn enter_typed_ahead_with_the_query_plays_a_result_of_that_query() {
        let songs = (0..100)
            .map(|i| am_apple::Song { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), ..Default::default() })
            .collect();
        let mut app = App::new(FakeCatalog::new(songs), RecordingEngine::default(), Saved::default());
        app.resize(200, 60);
        let mut term = Terminal::new(TestBackend::new(200, 60)).unwrap();
        // The box shows the results of an earlier query, "song 04": Song 004 is selected.
        for c in "song 04".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.prepare();
        assert_eq!(app.search_results()[0].name, "Song 004");
        // One batch, as a paste or a fast typist delivers it: finish the query, Enter, leave, quit.
        let (tx, rx) = mpsc::channel();
        for code in [KeyCode::Char('2'), KeyCode::Enter, KeyCode::Esc, KeyCode::Char('q')] {
            key(&tx, code);
        }
        drop(tx);
        let stats = event_loop(&mut term, &mut app, &rx, &AtomicBool::new(false), true, None, None).unwrap();
        let plays: Vec<_> = app.engine().sent.iter().filter(|c| matches!(c, Command::Play { .. })).collect();
        assert_eq!(plays, [&Command::Play { catalog_id: "c42".into(), position: None }], "{stats:?}");
    }

    #[test]
    fn holding_a_volume_key_writes_the_state_file_once_after_the_keys_stop() {
        let dir = std::env::temp_dir().join(format!("amtui-save-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = App::new(FakeCatalog::demo(1000), RecordingEngine::default(), Saved { volume: 0.5, view: View::Songs });
        app.resize(200, 60);
        let mut term = Terminal::new(TestBackend::new(200, 60)).unwrap();
        let (tx, rx) = mpsc::channel();
        let presser = std::thread::spawn(move || {
            // Key repeat: ten presses 40 ms apart, each its own batch, then the keys stop.
            for _ in 0..10 {
                key(&tx, KeyCode::Char('+'));
                std::thread::sleep(Duration::from_millis(40));
            }
            std::thread::sleep(SAVE_DELAY + Duration::from_millis(300));
            key(&tx, KeyCode::Char('q'));
        });
        let t = Instant::now();
        let stats = event_loop(&mut term, &mut app, &rx, &AtomicBool::new(false), true, Some(&path), None).unwrap();
        let took = t.elapsed();
        presser.join().unwrap();
        let on_disk = state::load(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(stats.saves, 1, "one write once the keys stopped, not one per key: {stats:?}");
        assert_eq!(on_disk, Saved { volume: 1.0, view: View::Songs });
        assert_eq!(stats.ticks, 0, "{stats:?}");
        assert!(stats.wakes <= 11, "one wake per key, none for timers: {stats:?}");
        assert!(took < Duration::from_millis(400 + 1000 + 300 + 300), "the loop took {took:?}");
    }

    #[test]
    fn while_playing_the_loop_ticks_at_4_hz() {
        let (mut app, mut term) = setup(100);
        let press = |app: &mut App<FakeCatalog, RecordingEngine>, code| app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('2'));
        let i = app.catalog().all_songs().iter().position(|s| s.catalog_id.is_some()).unwrap();
        for _ in 0..i {
            press(&mut app, KeyCode::Char('j'));
        }
        press(&mut app, KeyCode::Enter);
        let id = app.queue().current().unwrap().catalog_id.clone().unwrap();
        app.engine_mut().events.push_back(Event::Playing { catalog_id: id, position: 0.0, duration: 200.0, first_audio_ms: None });
        let (tx, rx) = mpsc::channel();
        let quitter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1100));
            key(&tx, KeyCode::Char('q'));
        });
        let stats = event_loop(&mut term, &mut app, &rx, &AtomicBool::new(false), true, None, None).unwrap();
        quitter.join().unwrap();
        assert!((3..=5).contains(&stats.ticks), "about four ticks a second: {stats:?}");
        assert!(stats.frames > stats.ticks, "each tick moves the bar: {stats:?}");
    }
}
