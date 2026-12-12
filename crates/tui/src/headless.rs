//! `prestissimo --headless`: the player without a terminal, for `prestissimo-mcp` when the TUI is not open. It is
//! driven only through its inbox (remote control over [`crate::control`], plus background
//! results) and the engine.
//!
//! The loop is [`crate::run_app`]'s without the drawing and the input thread: it sleeps until
//! the engine or the inbox wakes it, ticks at 4 Hz only while a song plays (the tick notices an
//! engine that dropped the song and keeps the reported position current), writes the volume a
//! moment after it last changed, and exits after [`IDLE_EXIT`] with nothing playing and no
//! request: idle, it has no timer but that one.

use crate::app::{App, PlayState};
use crate::catalog::Catalog;
use crate::engine::{EngineLink, Waker};
use crate::state;
use crate::{SAVE_DELAY, TICK};
use anyhow::Result;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The headless player exits after this long with nothing playing and no request.
pub const IDLE_EXIT: Duration = Duration::from_secs(15 * 60);

/// Why the loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The app quit.
    Quit,
    /// Nothing played and nobody asked for anything for the idle limit.
    Idle,
}

/// What the loop did, for tests: wake-ups, progress ticks, state file writes, and why it ended.
#[derive(Clone, Copy, Debug)]
struct LoopStats {
    wakes: u64,
    ticks: u64,
    saves: u64,
    exit: Exit,
}

/// How the loop is woken: by engine events and inbox updates, each through the same waker as
/// in `run_app` (one wake message per burst). The inbox's waker also marks activity, which holds
/// off the idle exit.
struct Wiring {
    rx: Receiver<()>,
    pending: Arc<AtomicBool>,
    activity: Arc<AtomicBool>,
    engine_wakes: bool,
}

fn wire<C: Catalog, E: EngineLink>(app: &mut App<C, E>) -> Wiring {
    let (tx, rx) = mpsc::channel::<()>();
    let pending = Arc::new(AtomicBool::new(false));
    let activity = Arc::new(AtomicBool::new(false));
    let waker: Waker = {
        let pending = pending.clone();
        Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = tx.send(());
            }
        })
    };
    if let Some(inbox) = app.inbox_ref() {
        let (waker, activity) = (waker.clone(), activity.clone());
        inbox.set_waker(Arc::new(move || {
            activity.store(true, Ordering::Release);
            waker();
        }));
    }
    let engine_wakes = app.engine_mut().set_waker(waker);
    Wiring { rx, pending, activity, engine_wakes }
}

/// Runs the player without a terminal until the app quits or it has idled for [`IDLE_EXIT`].
/// The volume is written to `state_path` (when given) once it stops changing, and at the end.
/// Remote control reaches it through the app's inbox: set one with [`App::set_inbox`] and serve
/// the matching notifier with [`crate::control::serve`].
pub fn run_headless<C: Catalog, E: EngineLink>(app: App<C, E>, state_path: Option<&Path>) -> Result<()> {
    run_headless_with(app, state_path, None)
}

/// [`run_headless`] that also keeps the Windows media overlay (and so the media keys) in step:
/// with no terminal, the keyboard's media keys are the only local control. They start with the
/// first song (see [`crate::media_keys::LazyMediaKeys`]), so a headless player started to answer
/// a player request such as what is playing or the queue, with nothing playing, registers no
/// media session. There is no status line here for a failure (a failed start, or SMTC not coming
/// up afterwards): whoever makes `media_keys` reports it, as
/// [`LazyMediaKeys::logging`](crate::media_keys::LazyMediaKeys::logging) does for
/// `prestissimo --headless`.
pub fn run_headless_with<C: Catalog, E: EngineLink>(
    mut app: App<C, E>,
    state_path: Option<&Path>,
    media_keys: Option<&mut crate::media_keys::LazyMediaKeys>,
) -> Result<()> {
    let wiring = wire(&mut app);
    let result = headless_loop(&mut app, &wiring, state_path, IDLE_EXIT, media_keys).map(|_| ());
    if let Some(path) = state_path {
        let _ = state::save(path, &app.saved());
    }
    // Dropping the app drops the engine link, which shuts the engine down.
    result
}

fn headless_loop<C: Catalog, E: EngineLink>(
    app: &mut App<C, E>,
    w: &Wiring,
    state_path: Option<&Path>,
    idle_exit: Duration,
    mut media_keys: Option<&mut crate::media_keys::LazyMediaKeys>,
) -> Result<LoopStats> {
    let mut stats = LoopStats { wakes: 0, ticks: 0, saves: 0, exit: Exit::Quit };
    let mut on_disk = app.saved();
    let mut seen = on_disk;
    let mut save_due: Option<Instant> = None;
    let mut next_tick: Option<Instant> = None;
    let mut idle_since: Option<Instant> = None;
    loop {
        w.pending.store(false, Ordering::Release);
        app.poll_engine();
        app.poll_inbox();
        app.prepare();
        // After everything that can change what plays, so a change reaches the overlay in the
        // pass that made it (the loop may sleep until the idle exit after this pass). A failure
        // is reported by whoever made the media keys (see run_headless_with).
        if let Some(keys) = media_keys.as_deref_mut() {
            let _ = keys.update(app.now_playing().as_ref());
        }
        // Nothing is drawn: the dirty flag is only reset.
        let _ = app.take_dirty();
        if app.should_quit() {
            return Ok(stats);
        }
        if app.has_deferred() {
            app.run_deferred();
            continue;
        }
        let now_saved = app.saved();
        if now_saved != seen {
            seen = now_saved;
            save_due = (state_path.is_some() && seen != on_disk).then(|| Instant::now() + SAVE_DELAY);
        }

        let now = Instant::now();
        let busy = matches!(app.player().state, PlayState::Playing | PlayState::Loading);
        if busy || w.activity.swap(false, Ordering::AcqRel) {
            idle_since = None;
        }
        if !busy && idle_since.is_none() {
            idle_since = Some(now);
        }
        let idle_due = idle_since.map(|t| t + idle_exit);
        if idle_due.is_some_and(|due| now >= due) {
            stats.exit = Exit::Idle;
            if let (Some(path), true) = (state_path, seen != on_disk) {
                let _ = state::save(path, &seen);
                stats.saves += 1;
            }
            return Ok(stats);
        }

        // Sleep until the engine or the inbox wakes us; while playing, at most until the next
        // tick; with a change to save, until it is due; and at most until the idle exit. A link
        // that cannot wake us is polled at the tick rate while its engine is up.
        let ticking = app.wants_tick() || (!w.engine_wakes && app.engine_alive());
        let tick_due = if ticking { Some(*next_tick.get_or_insert(now + TICK)) } else { None };
        if !ticking {
            next_tick = None;
        }
        let first = match tick_due.into_iter().chain(save_due).chain(idle_due).min() {
            // Unreachable in practice (idle always has a due time), but a plain wait is right.
            None => match w.rx.recv() {
                Ok(()) => true,
                Err(_) => return Ok(stats),
            },
            Some(due) => match w.rx.recv_timeout(due.saturating_duration_since(now)) {
                Ok(()) => true,
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => return Ok(stats),
            },
        };
        if first {
            stats.wakes += 1;
            while w.rx.try_recv().is_ok() {}
        } else {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FakeCatalog;
    use crate::engine::RecordingEngine;
    use crate::inbox::{inbox, Notifier, Update};
    use crate::state::Saved;
    use prestissimo_apple::Song;
    use prestissimo_protocol::control::{ControlRequest, ControlResponse, SongInfo};
    use prestissimo_protocol::{Command, Event};

    fn app_with_inbox(songs: usize) -> (App<FakeCatalog, RecordingEngine>, Notifier) {
        let songs = (0..songs)
            .map(|i| Song { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), duration_ms: 200_000, ..Default::default() })
            .collect();
        let mut app = App::new(FakeCatalog::new(songs), RecordingEngine::default(), Saved::default());
        let (n, inbox) = inbox();
        app.set_inbox(inbox);
        (app, n)
    }

    /// Sends a request the way the pipe server does and waits for the answer.
    fn ask(n: &Notifier, request: ControlRequest) -> ControlResponse {
        let (reply, answer) = mpsc::channel();
        n.send(Update::Control { request, reply });
        answer.recv_timeout(Duration::from_secs(3)).expect("the loop answers")
    }

    fn info(i: usize) -> SongInfo {
        SongInfo { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), duration_ms: 200_000, ..Default::default() }
    }

    #[test]
    fn idle_it_sleeps_without_a_timer_and_exits_after_the_idle_limit() {
        let (mut app, _n) = app_with_inbox(10);
        let w = wire(&mut app);
        let t = Instant::now();
        let stats = headless_loop(&mut app, &w, None, Duration::from_millis(300), None).unwrap();
        let took = t.elapsed();
        assert_eq!(stats.exit, Exit::Idle);
        assert_eq!((stats.wakes, stats.ticks, stats.saves), (0, 0, 0), "no wake-up at all while idle: {stats:?}");
        assert!(took >= Duration::from_millis(300) && took < Duration::from_millis(300 + 250), "{took:?}");
    }

    #[test]
    fn requests_are_answered_and_hold_off_the_idle_exit() {
        let (mut app, n) = app_with_inbox(10);
        let w = wire(&mut app);
        let client = std::thread::spawn(move || {
            let mut answers = Vec::new();
            for _ in 0..3 {
                std::thread::sleep(Duration::from_millis(150));
                answers.push(ask(&n, ControlRequest::SetVolume { percent: 70 }));
            }
            answers.push(ask(&n, ControlRequest::NowPlaying));
            answers
        });
        let dir = std::env::temp_dir().join(format!("prestissimo-headless-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let _ = std::fs::remove_dir_all(&dir);
        let t = Instant::now();
        let stats = headless_loop(&mut app, &w, Some(&path), Duration::from_millis(300), None).unwrap();
        let took = t.elapsed();
        let answers = client.join().unwrap();
        let on_disk = state::load(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(answers, [ControlResponse::Ok, ControlResponse::Ok, ControlResponse::Ok, ControlResponse::NowPlaying { now: None }]);
        assert_eq!(app.volume_percent(), 70);
        assert_eq!(on_disk.volume, 0.7, "the volume is written when the player exits");
        assert_eq!(stats.exit, Exit::Idle);
        assert_eq!(stats.ticks, 0, "{stats:?}");
        // Three requests 150 ms apart, then 300 ms of idling after the last one.
        assert!(took >= Duration::from_millis(450 + 300) && took < Duration::from_millis(450 + 300 + 300), "{took:?}");
    }

    #[test]
    fn a_link_that_cannot_wake_it_is_polled_at_4_hz_and_playing_never_idles_out() {
        let (mut app, n) = app_with_inbox(10);
        let w = wire(&mut app);
        assert_eq!(app.handle_control(ControlRequest::Play { songs: (0..10).map(info).collect(), start: 0 }), ControlResponse::Ok);
        app.engine_mut().events.push_back(Event::Playing { catalog_id: "c0".into(), position: 0.0, duration: 200.0, first_audio_ms: None });
        let client = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1100));
            ask(&n, ControlRequest::Pause)
        });
        let t = Instant::now();
        // An idle limit far shorter than the song: playing is never idle.
        let stats = headless_loop(&mut app, &w, None, Duration::from_millis(200), None).unwrap();
        let took = t.elapsed();
        assert_eq!(client.join().unwrap(), ControlResponse::Ok);
        assert_eq!(stats.exit, Exit::Idle);
        // About four ticks a second while playing (the fake engine cannot wake the loop, so it
        // is polled at the same rate while up: the 200 ms of idling add a tick or so).
        assert!((4..=6).contains(&stats.ticks), "{stats:?}");
        assert!(took >= Duration::from_millis(1100 + 200) && took < Duration::from_millis(1100 + 200 + 400), "{took:?}");
        let np = app.now_playing().unwrap();
        assert_eq!(np.state, "paused");
        assert!(np.position > 0.5, "the tick moved the reported position on: {np:?}");
        assert_eq!(app.engine().sent.last(), Some(&Command::Pause));
    }

    /// [`RecordingEngine`] behind a link that, like `ProcessEngine`, can wake the loop: the loop
    /// then has no reason to poll it, and must tick only while a song plays.
    #[derive(Default)]
    struct WakingEngine {
        inner: RecordingEngine,
        waker: Option<Waker>,
    }

    impl EngineLink for WakingEngine {
        fn send(&mut self, cmd: Command) -> Result<()> {
            self.inner.send(cmd)
        }
        fn try_recv(&mut self) -> Option<Event> {
            self.inner.try_recv()
        }
        fn set_waker(&mut self, waker: Waker) -> bool {
            self.waker = Some(waker);
            true
        }
    }

    #[test]
    fn with_a_link_that_wakes_it_it_ticks_only_while_playing() {
        let songs = (0..10)
            .map(|i| Song { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), duration_ms: 200_000, ..Default::default() })
            .collect();
        let mut app = App::new(FakeCatalog::new(songs), WakingEngine::default(), Saved::default());
        let (n, inbox) = inbox();
        app.set_inbox(inbox);
        let w = wire(&mut app);
        assert!(w.engine_wakes && app.engine().waker.is_some());
        assert_eq!(app.handle_control(ControlRequest::Play { songs: (0..10).map(info).collect(), start: 0 }), ControlResponse::Ok);
        app.engine_mut().inner.events.push_back(Event::Playing { catalog_id: "c0".into(), position: 0.0, duration: 200.0, first_audio_ms: None });
        let client = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            ask(&n, ControlRequest::Pause)
        });
        let t = Instant::now();
        // Paused for the whole idle limit, with the engine still up.
        let stats = headless_loop(&mut app, &w, None, Duration::from_millis(1000), None).unwrap();
        let took = t.elapsed();
        assert_eq!(client.join().unwrap(), ControlResponse::Ok);
        assert_eq!(stats.exit, Exit::Idle);
        assert_eq!(app.player().state, PlayState::Paused);
        assert!(app.engine_alive(), "the engine is up while paused: the case a needless tick would show in");
        assert_eq!(app.engine().inner.sent.last(), Some(&Command::Pause));
        // 600 ms of playing make two ticks (at 250 and 500 ms). A loop that also ticked while
        // paused with a live engine would add four more over the 1 s of idling.
        assert!((1..=3).contains(&stats.ticks), "no tick while paused: {stats:?}");
        assert!(took >= Duration::from_millis(600 + 1000) && took < Duration::from_millis(600 + 1000 + 400), "{took:?}");
    }

    #[test]
    fn a_50k_song_play_request_is_answered_within_budget() {
        let (mut app, n) = app_with_inbox(10);
        let w = wire(&mut app);
        // Largest plausible request: a whole 50,000-song library played from the top.
        let songs: Vec<SongInfo> = (0..50_000).map(info).collect();
        let client = std::thread::spawn(move || {
            let t = Instant::now();
            let answer = ask(&n, ControlRequest::Play { songs, start: 0 });
            let took = t.elapsed();
            let queue = ask(&n, ControlRequest::Queue { limit: 500 });
            // The fake engine never reports the song started, so it would load forever (and a
            // loading player never idles out): a pause stops the load.
            let paused = ask(&n, ControlRequest::Pause);
            (answer, took, queue, paused)
        });
        let stats = headless_loop(&mut app, &w, None, Duration::from_millis(200), None).unwrap();
        let (answer, took, queue, paused) = client.join().unwrap();
        assert_eq!(answer, ControlResponse::Ok);
        assert!(took < Duration::from_millis(250), "a 50,000-song Play took {took:?}");
        match queue {
            ControlResponse::Queue { current: Some(0), songs } => assert_eq!(songs.len(), 500),
            other => panic!("{other:?}"),
        }
        assert_eq!(paused, ControlResponse::Ok);
        assert_eq!(stats.exit, Exit::Idle);
        assert_eq!(app.queue().len(), 50_000);
    }

    /// prestissimo-mcp drives the headless loop: an idle spell, then Play, Next and Pause, each answered
    /// before the next, then the idle exit. Nothing else wakes the loop before the idle exit (the
    /// engine link can wake it, a loading or paused song does not tick, and the exit is further
    /// off than the client waits). With media keys, the client also checks after each answer that
    /// the overlay got the change before the loop slept again. Returns the loop's stats, the
    /// starts of the media keys and what reached the overlay.
    fn remote_session(with_keys: bool) -> (LoopStats, u64, Vec<Option<crate::media_keys::Shown>>) {
        use std::sync::atomic::AtomicU64;
        let songs = (0..10)
            .map(|i| Song { catalog_id: Some(format!("c{i}")), name: format!("Song {i:03}"), duration_ms: 200_000, ..Default::default() })
            .collect();
        let mut app = App::new(FakeCatalog::new(songs), WakingEngine::default(), Saved::default());
        let (n, inbox) = inbox();
        app.set_inbox(inbox);
        let w = wire(&mut app);
        assert!(w.engine_wakes);
        let starts = Arc::new(AtomicU64::new(0));
        let (keys, forwards) = crate::media_keys::MediaKeys::detached();
        let mut lazy = {
            let starts = starts.clone();
            crate::media_keys::LazyMediaKeys::new(move || {
                starts.fetch_add(1, Ordering::Relaxed);
                Ok(keys)
            })
        };
        /// Pauses the player if the client fails an assertion: a loading song never idles out,
        /// and the loop would wait for good.
        struct PauseIfPanicking(Notifier);
        impl Drop for PauseIfPanicking {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    let (reply, _) = mpsc::channel();
                    self.0.send(Update::Control { request: ControlRequest::Pause, reply });
                }
            }
        }
        let client = {
            let starts = starts.clone();
            std::thread::spawn(move || {
                let _pause = PauseIfPanicking(n.clone());
                let mut shown = Vec::new();
                std::thread::sleep(Duration::from_millis(200));
                assert_eq!(starts.load(Ordering::Relaxed), 0, "nothing in the player: no media session");
                let play = ControlRequest::Play { songs: (0..10).map(info).collect(), start: 0 };
                for request in [play, ControlRequest::Next, ControlRequest::Pause] {
                    assert_eq!(ask(&n, request), ControlResponse::Ok);
                    if with_keys {
                        // Well before the idle exit, the only later pass: a forward left for a
                        // later pass would not come in time.
                        shown.push(forwards.recv_timeout(Duration::from_millis(300)).expect("forwarded by the pass that made the change"));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                (shown, forwards)
            })
        };
        let idle_exit = Duration::from_millis(700);
        let t = Instant::now();
        let stats = headless_loop(&mut app, &w, None, idle_exit, with_keys.then_some(&mut lazy)).unwrap();
        let took = t.elapsed();
        let (mut shown, forwards) = client.join().expect("the client's checks passed");
        // Whatever reached the overlay after the last change: the idle spell and the exit.
        shown.extend(forwards.try_iter());
        assert_eq!(stats.exit, Exit::Idle);
        // 200 + 3 x 50 ms of requests, then the idle limit after the pause, plus the work.
        assert!(took >= Duration::from_millis(300) + idle_exit && took < Duration::from_millis(350 + 300) + idle_exit, "{took:?}");
        (stats, starts.load(Ordering::Relaxed), shown)
    }

    #[test]
    fn media_keys_start_with_the_first_song_and_get_each_change_in_the_pass_that_made_it() {
        use crate::media_keys::Status;
        let (with, starts, shown) = remote_session(true);
        let (without, _, _) = remote_session(false);
        assert_eq!(starts, 1, "started once, by Play");
        let seen: Vec<_> = shown.iter().map(|s| s.as_ref().map(|s| (s.title.as_str(), s.status))).collect();
        assert_eq!(seen, [Some(("Song 000", Status::Playing)), Some(("Song 001", Status::Playing)), Some(("Song 001", Status::Paused))], "one forward per change, none while idle");
        // The overlay costs the loop nothing: one wake per request, no timer.
        assert_eq!((with.wakes, with.ticks), (3, 0), "{with:?}");
        assert_eq!((with.wakes, with.ticks), (without.wakes, without.ticks), "with {with:?}, without {without:?}");
    }
}
