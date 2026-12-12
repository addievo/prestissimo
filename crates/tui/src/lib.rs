//! prestissimo's terminal UI: a native Apple Music player front end (ratatui + crossterm, no browser
//! engine). Playback runs in the `prestissimo-engine` child process, driven over [`engine::EngineLink`].
//!
//! The event loop sleeps until something happens: a key, a resize, or an engine event (the
//! engine link wakes it from its reader thread). While a song plays it also ticks at 4 Hz for the
//! progress bar, and a second after the volume or view last changed it wakes once to save them;
//! otherwise, idle, there is no timer at all. It redraws only when the state changed, and draws
//! only the visible rows of any list.

pub mod app;
pub mod autoplay;
pub mod browse_worker;
pub mod catalog;
pub mod control;
pub mod engine;
pub mod headless;
pub mod inbox;
pub mod login;
pub mod media_keys;
pub mod online;
pub mod queue;
pub mod rng;
pub mod setup;
pub mod sidebar;
pub mod signin;
pub mod launch;
pub mod state;
pub mod ui;

pub use app::{App, View};
/// The "more" menus, ratings and mute (a child module of `app`).
pub use app::actions;
/// Apple Music's pages, stations and the sidebar's keys (a child module of `app`).
pub use app::pages;
/// Settings, the keys overlay and Hide explicit songs (a child module of `app`).
pub use app::settings;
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
    /// A key that came inside a paste ([`input_wake`]): see [`App::handle_pasted_key`].
    PastedKey(crossterm::event::KeyEvent),
    InputFailed(std::io::Error),
    Engine,
}

/// A terminal event as the loop takes it. The Windows console delivers a paste as key events,
/// all at once: a Tab with more input already waiting right behind it (`more_waiting`, asked only
/// for a Tab) is part of a paste, not the user leaving the search box. A Tab typed alone has
/// nothing behind it yet (not even its own key release).
fn input_wake(ev: TermEvent, more_waiting: impl FnOnce() -> bool) -> Wake {
    use crossterm::event::{KeyCode, KeyEventKind};
    match ev {
        TermEvent::Key(k) if k.code == KeyCode::Tab && k.kind != KeyEventKind::Release && more_waiting() => Wake::PastedKey(k),
        ev => Wake::Input(ev),
    }
}

/// Runs the player on this terminal until the user quits, with the saved volume, sidebar and
/// settings from `%APPDATA%\prestissimo\state.json` (written back once they stop changing, and on
/// quit). It starts where Settings' "Open on" says: Home, as the web app does, unless changed.
pub fn run<C: Catalog, E: EngineLink>(catalog: C, engine: E) -> Result<()> {
    let path = state::state_path();
    let saved = state::load(&path);
    let app = App::new(catalog, engine, Saved { view: saved.start_view(), ..saved });
    run_app(app, &path)
}

/// Runs an already built app (for a startup status message, say); state is saved to `state_path`.
pub fn run_app<C: Catalog, E: EngineLink>(app: App<C, E>, state_path: &Path) -> Result<()> {
    run_app_with(app, state_path, None)
}

/// [`run_app`] that also keeps the Windows media overlay (and so the media keys) in step. They
/// start with the first song (see [`media_keys::LazyMediaKeys`]); should that fail, the status
/// line says why.
pub fn run_app_with<C: Catalog, E: EngineLink>(
    mut app: App<C, E>,
    state_path: &Path,
    media_keys: Option<&mut media_keys::LazyMediaKeys>,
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
                    let wake = input_wake(ev, || crossterm::event::poll(Duration::ZERO).unwrap_or(false));
                    if tx.send(wake).is_err() {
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
    mut media_keys: Option<&mut media_keys::LazyMediaKeys>,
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
        // After everything that can change what plays, so a change reaches the overlay in the
        // pass that made it (the loop may sleep for good after this pass).
        if let Some(keys) = media_keys.as_deref_mut() {
            if let Some(e) = keys.update(app.now_playing().as_ref()) {
                app.set_status(format!("Media keys are off: {e:#}"));
            }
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
                Wake::PastedKey(key) => app.handle_pasted_key(key),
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
    use prestissimo_protocol::{Command, Event};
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
        key(&tx, KeyCode::Char('/')); // into the search box (the app starts on the lists)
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
    fn a_pasted_tab_in_the_search_box_is_a_space_so_a_pasted_row_stays_text() {
        use crossterm::event::KeyEventKind;
        let tab = || TermEvent::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        // The input thread: a Tab with input waiting right behind it is pasted; alone it is typed.
        assert!(matches!(input_wake(tab(), || true), Wake::PastedKey(k) if k.code == KeyCode::Tab));
        assert!(matches!(input_wake(tab(), || false), Wake::Input(TermEvent::Key(k)) if k.code == KeyCode::Tab));
        let letter = TermEvent::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(matches!(input_wake(letter, || panic!("only a Tab asks")), Wake::Input(_)));
        let release = TermEvent::Key(KeyEvent::new_with_kind(KeyCode::Tab, KeyModifiers::NONE, KeyEventKind::Release));
        assert!(matches!(input_wake(release, || panic!("a release is no Tab typed")), Wake::Input(_)));

        // A spreadsheet row pasted into the box, as the Windows console delivers it: its Tab is
        // a space, and the letters after it ('1', Space, 'r', 's', 'q') stay text.
        let (mut app, mut term) = setup(100);
        let (tx, rx) = mpsc::channel();
        key(&tx, KeyCode::Char('/'));
        for c in "song".chars() {
            key(&tx, KeyCode::Char(c));
        }
        tx.send(Wake::PastedKey(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))).unwrap();
        for c in "01 rsq".chars() {
            key(&tx, KeyCode::Char(c));
        }
        drop(tx);
        let view = app.view();
        let (repeat, shuffle) = (app.queue().repeat(), app.queue().shuffle());
        event_loop(&mut term, &mut app, &rx, &AtomicBool::new(false), true, None, None).unwrap();
        assert_eq!(app.search_query(), "song 01 rsq");
        assert!(app.search_focused(), "still in the box");
        assert!(!app.should_quit(), "q stayed text");
        assert_eq!(app.view(), view);
        assert_eq!((app.queue().repeat(), app.queue().shuffle()), (repeat, shuffle), "r and s stayed text");
        assert!(app.engine().sent.iter().all(|c| !matches!(c, Command::Play { .. } | Command::Pause | Command::Resume)), "Space stayed text");

        // A Tab typed alone leaves the box for the results, as Esc does.
        let (tx, rx) = mpsc::channel();
        tx.send(Wake::Input(tab())).unwrap();
        drop(tx);
        event_loop(&mut term, &mut app, &rx, &AtomicBool::new(false), true, None, None).unwrap();
        assert!(!app.search_focused());
        assert_eq!(app.search_query(), "song 01 rsq");
    }

    #[test]
    fn enter_typed_ahead_with_the_query_plays_a_result_of_that_query() {
        let songs = (0..100)
            .map(|i| prestissimo_apple::Song { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), ..Default::default() })
            .collect();
        let mut app = App::new(FakeCatalog::new(songs), RecordingEngine::default(), Saved::default());
        app.resize(200, 60);
        let mut term = Terminal::new(TestBackend::new(200, 60)).unwrap();
        // The box shows the results of an earlier query, "song 04": Song 004 is selected.
        for c in "/song 04".chars() {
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
        let dir = std::env::temp_dir().join(format!("prestissimo-save-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = App::new(FakeCatalog::demo(1000), RecordingEngine::default(), Saved { volume: 0.5, view: View::Songs, ..Saved::default() });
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
        assert_eq!(on_disk, Saved { volume: 1.0, view: View::Songs, ..Saved::default() });
        assert_eq!(stats.ticks, 0, "{stats:?}");
        assert!(stats.wakes <= 11, "one wake per key, none for timers: {stats:?}");
        assert!(took < Duration::from_millis(400 + 1000 + 300 + 300), "the loop took {took:?}");
    }

    #[test]
    fn while_playing_the_loop_ticks_at_4_hz() {
        let (mut app, mut term) = setup(100);
        let press = |app: &mut App<FakeCatalog, RecordingEngine>, code| app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('5'));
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

    /// [`RecordingEngine`] behind a link that can wake the loop, as `ProcessEngine` can: the loop
    /// then never polls it, and ticks only while a song plays.
    #[derive(Default)]
    struct WakingEngine {
        inner: RecordingEngine,
        waker: Option<engine::Waker>,
    }

    impl EngineLink for WakingEngine {
        fn send(&mut self, cmd: Command) -> Result<()> {
            self.inner.send(cmd)
        }
        fn try_recv(&mut self) -> Option<Event> {
            self.inner.try_recv()
        }
        fn set_waker(&mut self, waker: engine::Waker) -> bool {
            self.waker = Some(waker);
            true
        }
    }

    /// Quits the loop when dropped (the search box must not have the focus, or `q` is typed
    /// into it), so a client that fails an assertion still ends the loop.
    struct QuitOnDrop(Sender<Wake>);

    impl Drop for QuitOnDrop {
        fn drop(&mut self) {
            if std::thread::panicking() {
                // Whatever has the focus now: leave the search box first.
                key(&self.0, KeyCode::Esc);
            }
            key(&self.0, KeyCode::Char('q'));
        }
    }

    /// Remote control (prestissimo-mcp) drives the TUI loop through the inbox: an idle spell, then Play,
    /// Next and Pause, each answered before the next, then another idle spell and `q`. Nothing
    /// else wakes the loop: the engine link can wake it, and a loading or paused song does not
    /// tick. With media keys, the client also checks after each answer that the overlay got the
    /// change before the loop slept again, and that it got nothing while idle. Returns the loop's
    /// stats, the starts of the media keys and what reached the overlay.
    fn remote_session(with_keys: bool) -> (LoopStats, u64, Vec<Option<media_keys::Shown>>) {
        use prestissimo_protocol::control::{ControlRequest, ControlResponse, SongInfo};
        let songs = (0..10)
            .map(|i| prestissimo_apple::Song { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), duration_ms: 200_000, ..Default::default() })
            .collect();
        let mut app = App::new(FakeCatalog::new(songs), WakingEngine::default(), Saved::default());
        app.resize(200, 60);
        // Out of the search box (focused at start), so that `q` quits.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let (n, inbox) = inbox();
        app.set_inbox(inbox);
        let mut term = Terminal::new(TestBackend::new(200, 60)).unwrap();
        // Wired as run_app_with wires it.
        let (tx, rx) = mpsc::channel::<Wake>();
        let pending = Arc::new(AtomicBool::new(false));
        let waker: engine::Waker = {
            let (tx, pending) = (tx.clone(), pending.clone());
            Arc::new(move || {
                if !pending.swap(true, Ordering::AcqRel) {
                    let _ = tx.send(Wake::Engine);
                }
            })
        };
        app.inbox_ref().unwrap().set_waker(waker.clone());
        let engine_wakes = app.engine_mut().set_waker(waker);
        assert!(engine_wakes);

        let starts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (keys, forwards) = media_keys::MediaKeys::detached();
        let mut lazy = {
            let starts = starts.clone();
            media_keys::LazyMediaKeys::new(move || {
                starts.fetch_add(1, Ordering::Relaxed);
                Ok(keys)
            })
        };
        let client = {
            let starts = starts.clone();
            std::thread::spawn(move || {
                let _quit = QuitOnDrop(tx);
                let ask = |request| {
                    let (reply, answer) = mpsc::channel();
                    n.send(Update::Control { request, reply });
                    answer.recv_timeout(Duration::from_secs(3)).expect("the loop answers")
                };
                let mut shown = Vec::new();
                std::thread::sleep(Duration::from_millis(200));
                assert_eq!(starts.load(Ordering::Relaxed), 0, "nothing in the player: no media session");
                let info = |i: usize| SongInfo { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), duration_ms: 200_000, ..Default::default() };
                let play = ControlRequest::Play { songs: (0..10).map(info).collect(), start: 0 };
                for request in [play, ControlRequest::Next, ControlRequest::Pause] {
                    assert_eq!(ask(request), ControlResponse::Ok);
                    if with_keys {
                        // Nothing wakes the loop again before this: a forward left for a later
                        // pass would never come.
                        shown.push(forwards.recv_timeout(Duration::from_secs(1)).expect("forwarded by the pass that made the change"));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(Duration::from_millis(300));
                (shown, forwards)
            })
        };
        let t = Instant::now();
        let stats = event_loop(&mut term, &mut app, &rx, &pending, engine_wakes, None, with_keys.then_some(&mut lazy)).unwrap();
        let took = t.elapsed();
        let (mut shown, forwards) = client.join().expect("the client's checks passed");
        // Whatever reached the overlay after the last change: the idle spell and the quit.
        shown.extend(forwards.try_iter());
        // 200 + 3 x 50 + 300 ms of waiting, plus the work itself.
        assert!(took < Duration::from_millis(650 + 350), "the session took {took:?}");
        (stats, starts.load(Ordering::Relaxed), shown)
    }

    #[test]
    fn media_keys_start_with_the_first_song_and_get_each_change_in_the_pass_that_made_it() {
        let (with, starts, shown) = remote_session(true);
        let (without, _, _) = remote_session(false);
        assert_eq!(starts, 1, "started once, by Play");
        let seen: Vec<_> = shown.iter().map(|s| s.as_ref().map(|s| (s.title.as_str(), s.status))).collect();
        use media_keys::Status;
        assert_eq!(seen, [Some(("Song 000", Status::Playing)), Some(("Song 001", Status::Playing)), Some(("Song 001", Status::Paused))], "one forward per change, none while idle");
        // The overlay costs the loop nothing: three requests and the quit, no timer.
        assert_eq!((with.wakes, with.ticks), (4, 0), "{with:?}");
        assert_eq!((with.wakes, with.ticks), (without.wakes, without.ticks), "with {with:?}, without {without:?}");
    }
}
