//! Media keys and the Windows media overlay (System Media Transport Controls, SMTC).
//!
//! Keyboard media keys, Bluetooth headset buttons and the media controls of the Windows volume
//! flyout reach a desktop app only through SMTC, which Windows ties to a window. The console
//! window belongs to the terminal, not to prestissimo, so [`start`] gives prestissimo a window of its own:
//! an invisible top-level tool window (never shown, no taskbar or Alt+Tab entry) on a thread of
//! its own. Button presses reach the UI loop through the inbox as
//! [`Update::MediaKey`](crate::inbox::Update::MediaKey), whichever window has the focus (a game,
//! say).
//!
//! The other way, [`MediaKeys::update`] tells the overlay what is playing. It is meant to be
//! called on every pass of the UI loop and forwards only real changes (see [`Dedup`]): a new
//! song, a new state, or a position jump. While the status says playing, the overlay moves the
//! position along by itself. Between changes the thread sleeps in `GetMessageW`: no polling, and
//! no CPU while idle.
//!
//! The loops hold them as [`LazyMediaKeys`], which start them with the first song rather than at
//! launch: Windows may send the keyboard's play/pause key to any registered media session, and
//! a prestissimo session with nothing in it (the TUI before its first song, or the headless player
//! prestissimo-mcp starts to answer a player request such as what is playing or the queue) must not take
//! that key from the app the user paused.
//!
//! Two failures are possible. The window cannot be created: [`start`] returns the error. SMTC
//! does not come up on the thread afterwards ([`start`] has returned by then, so the first song
//! never waits for SMTC): the thread hands the reason on. [`LazyMediaKeys::on`] (the TUI) shows
//! either on the status line; [`LazyMediaKeys::logging`] (`prestissimo --headless`, which has none) logs
//! either.

use crate::inbox::{Notifier, Update};
use prestissimo_protocol::control::{NowPlaying, SongInfo};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A position further than this (seconds) from where the overlay has it (moved along in real
/// time while playing) is a jump, a seek say, and is forwarded.
pub const POSITION_JUMP: f64 = 2.0;
/// Durations closer than this (seconds) are the same: the engine's figure differs from the
/// catalogue's by a fraction of a second.
pub const DURATION_SLACK: f64 = 1.0;
/// How long dropping [`MediaKeys`] waits for its thread to leave the overlay and close its window
/// (normally about a millisecond). A thread stuck in a Windows call is left to the end of the
/// process instead of hanging the player after the terminal is restored, or keeping a headless
/// player (and its control pipe) alive.
pub const STOP_WAIT: Duration = Duration::from_secs(1);

/// The playback status the overlay shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Playing,
    Paused,
    Stopped,
}

impl Status {
    /// For a [`NowPlaying::state`]. A loading song shows as playing: Windows then turns the one
    /// play/pause key into Pause, which stops the load the way Space does.
    pub fn of(state: &str) -> Status {
        match state {
            "playing" | "loading" => Status::Playing,
            "paused" => Status::Paused,
            _ => Status::Stopped,
        }
    }
}

/// What the overlay shows for a song.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub status: Status,
    /// Seconds.
    pub position: f64,
    /// Seconds; 0 when unknown.
    pub duration: f64,
}

impl Shown {
    pub fn of(now: &NowPlaying) -> Shown {
        let duration = if now.duration > 0.0 { now.duration } else { now.song.duration_ms as f64 / 1000.0 };
        Shown {
            title: now.song.name.clone(),
            artist: now.song.artist.clone(),
            album: now.song.album.clone(),
            status: Status::of(&now.state),
            // NaN and negatives count as the start.
            position: now.position.max(0.0),
            duration,
        }
    }
}

/// Decides what reaches the overlay: one forward per real change (the song, the state, the
/// duration, or a position jump over [`POSITION_JUMP`]) and nothing for the 4 Hz progress ticks,
/// volume changes or redraws in between. Pure: the clock is a parameter.
#[derive(Debug, Default)]
pub struct Dedup {
    /// What the overlay was last given; None while it shows nothing.
    last: Option<Given>,
    /// The overlay may not show `last` (showing it failed): the next check forwards whatever it
    /// gets, changed or not.
    unsure: bool,
}

#[derive(Debug)]
struct Given {
    song: SongInfo,
    state: String,
    position: f64,
    duration: f64,
    at: Instant,
}

impl Given {
    fn differs(&self, now: &NowPlaying, at: Instant) -> bool {
        if self.song != now.song || self.state != now.state || (self.duration - now.duration).abs() > DURATION_SLACK {
            return true;
        }
        // Where the overlay has it by now: it moves the position along while playing.
        let mut expected = self.position;
        if self.state == "playing" {
            expected += at.saturating_duration_since(self.at).as_secs_f64();
        }
        (now.position - expected).abs() > POSITION_JUMP
    }
}

impl Dedup {
    /// What to forward for `now` at `at`: None when the overlay already shows it, `Some(None)` to
    /// clear the overlay, `Some(Some(shown))` for a change.
    pub fn check(&mut self, now: Option<&NowPlaying>, at: Instant) -> Option<Option<Shown>> {
        let unsure = std::mem::take(&mut self.unsure);
        let Some(now) = now else {
            let was_showing = self.last.take().is_some();
            return (was_showing || unsure).then_some(None);
        };
        if !unsure && self.last.as_ref().is_some_and(|given| !given.differs(now, at)) {
            return None;
        }
        self.last = Some(Given { song: now.song.clone(), state: now.state.clone(), position: now.position, duration: now.duration, at });
        Some(Some(Shown::of(now)))
    }

    /// The overlay failed to take the last forward and may show anything: the next
    /// [`check`](Dedup::check) forwards what it gets even when nothing changed, then dedups as
    /// before.
    pub fn resync(&mut self) {
        self.unsure = true;
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the UI side and the window thread share.
#[derive(Debug, Default)]
struct Shared {
    /// The window's raw handle while its thread runs it; None once it goes away, so that no
    /// message is ever posted to a handle Windows may have handed to another window since.
    window: Mutex<Option<isize>>,
    /// A wake-up is already queued: one message per burst of changes.
    pending: AtomicBool,
    /// The overlay did not take a change (showing it failed, or its wake-up was refused): the
    /// next [`MediaKeys::update`] forwards the current state again, changed or not. While a song
    /// plays that is the next tick; otherwise the next key or event.
    resync: AtomicBool,
    /// Changes the overlay took (for tests and diagnostics).
    applied: AtomicU64,
    /// For tests: SMTC "fails to come up" with this reason, before anything registers with it.
    #[cfg(test)]
    fail_overlay: Option<String>,
}

impl Shared {
    /// Why SMTC must fail to come up (tests only); None: bring it up.
    #[cfg(test)]
    fn overlay_fails(&self) -> Option<String> {
        self.fail_overlay.clone()
    }

    #[cfg(not(test))]
    fn overlay_fails(&self) -> Option<String> {
        None
    }

    /// Posts `msg` to the window; false when there is no window or its queue refused it.
    fn post(&self, msg: u32) -> bool {
        // Held while posting: the thread cannot let the window go meanwhile.
        let window = lock(&self.window);
        (*window).is_some_and(|w| platform::post(w, msg))
    }
}

/// Media keys and the media overlay, for as long as this lives. Dropping it takes prestissimo off the
/// overlay and ends the thread.
#[derive(Debug)]
pub struct MediaKeys {
    dedup: Mutex<Dedup>,
    tx: Sender<Option<Shown>>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// Disconnected once the thread has ended (its sender drops with the thread).
    done: Mutex<Receiver<()>>,
}

/// Where the thread sends why SMTC did not come up (called at most once, on that thread).
type Report = Box<dyn FnOnce(String) + Send>;

/// Starts the media keys thread: presses arrive through `notifier` as
/// [`Update::MediaKey`](crate::inbox::Update::MediaKey). Returns once the window exists (a few
/// milliseconds: about 5 ms measured for a process's first window); SMTC comes up on the thread
/// right after, and should it fail, the reason arrives
/// as an [`Update::Status`](crate::inbox::Update::Status) message (media keys then do nothing,
/// and [`MediaKeys::update`] costs next to nothing). The UI loops start them through
/// [`LazyMediaKeys`], with the first song.
pub fn start(notifier: Notifier) -> anyhow::Result<MediaKeys> {
    let report = status_report(notifier.clone());
    start_in(notifier, report, Shared::default())
}

/// What [`start`] does with the reason: the status line.
fn status_report(notifier: Notifier) -> Report {
    Box::new(move |why| notifier.send(Update::Status(format!("Media keys are unavailable: {why}"))))
}

fn start_in(notifier: Notifier, report: Report, shared: Shared) -> anyhow::Result<MediaKeys> {
    let (tx, rx) = mpsc::channel();
    let (done_tx, done) = mpsc::channel();
    let shared = Arc::new(shared);
    let thread = platform::spawn(notifier, rx, shared.clone(), done_tx, report)?;
    Ok(MediaKeys { dedup: Mutex::default(), tx, shared, thread: Some(thread), done: Mutex::new(done) })
}

impl MediaKeys {
    /// Media keys without a thread or a window, for tests of the loops: what
    /// [`update`](MediaKeys::update) forwards stays in the returned channel.
    #[cfg(test)]
    pub(crate) fn detached() -> (MediaKeys, Receiver<Option<Shown>>) {
        let (tx, rx) = mpsc::channel();
        let (_, done) = mpsc::channel();
        let keys = MediaKeys { dedup: Mutex::default(), tx, shared: Arc::new(Shared::default()), thread: None, done: Mutex::new(done) };
        (keys, rx)
    }

    /// Tells the overlay what is playing (None: nothing). Cheap enough for every pass of the UI
    /// loop: it forwards only real changes (see [`Dedup`]), and a burst of them costs one
    /// wake-up of the window thread.
    pub fn update(&self, now: Option<&NowPlaying>) {
        let change = {
            let mut dedup = lock(&self.dedup);
            // A plain load first: the usual pass costs no read-modify-write.
            if self.shared.resync.load(Ordering::Relaxed) && self.shared.resync.swap(false, Ordering::AcqRel) {
                dedup.resync();
            }
            dedup.check(now, Instant::now())
        };
        let Some(change) = change else { return };
        if self.tx.send(change).is_err() {
            return; // the thread is gone (SMTC failed to come up)
        }
        if !self.shared.pending.swap(true, Ordering::AcqRel) && !self.shared.post(platform::WM_SHOW) {
            self.shared.pending.store(false, Ordering::Release);
            // Without a window the thread is gone and nothing can show this. A window whose
            // queue refused the wake-up gets the current state again on the next call.
            if lock(&self.shared.window).is_some() {
                self.shared.resync.store(true, Ordering::Release);
            }
        }
    }
}

impl Drop for MediaKeys {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else { return };
        // WM_QUIT ends the thread's message loop; it then leaves the overlay and closes its window.
        let told = self.shared.post(platform::WM_QUIT);
        // A thread that could not be told is not waited for (it would never end), unless it is
        // ending by itself already (its window is gone); and none is waited for longer than
        // STOP_WAIT. A thread not joined is detached when its handle drops here, and the end of
        // the process ends it.
        if told || lock(&self.shared.window).is_none() {
            let done = self.done.get_mut().unwrap_or_else(|e| e.into_inner());
            if let Err(RecvTimeoutError::Disconnected) = done.recv_timeout(STOP_WAIT) {
                let _ = thread.join();
            }
        }
    }
}

/// [`MediaKeys`] that start the first time something is in the player (a song loading, playing,
/// paused or stopped: [`App::now_playing`](crate::App::now_playing) is Some), not before: until
/// then prestissimo registers no media session that could take the play/pause key from another app
/// (see the module docs). Once started they stay up until dropped.
pub struct LazyMediaKeys {
    state: Lazy,
}

enum Lazy {
    /// Not needed yet: how to start them.
    Waiting(Box<dyn FnOnce() -> anyhow::Result<MediaKeys>>),
    Running(MediaKeys),
    /// Starting failed: not tried again.
    Off,
}

impl std::fmt::Debug for LazyMediaKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.state {
            Lazy::Waiting(_) => f.write_str("LazyMediaKeys(waiting)"),
            Lazy::Running(keys) => f.debug_tuple("LazyMediaKeys").field(keys).finish(),
            Lazy::Off => f.write_str("LazyMediaKeys(off)"),
        }
    }
}

impl LazyMediaKeys {
    /// Media keys that `start` starts when they are first needed.
    pub fn new(start: impl FnOnce() -> anyhow::Result<MediaKeys> + 'static) -> LazyMediaKeys {
        LazyMediaKeys { state: Lazy::Waiting(Box::new(start)) }
    }

    /// Media keys whose presses arrive through `notifier` ([`start`]), started when first needed.
    /// A failed start comes back from [`update`](LazyMediaKeys::update); SMTC failing to come up
    /// afterwards arrives as a status message.
    pub fn on(notifier: Notifier) -> LazyMediaKeys {
        LazyMediaKeys::new(move || start(notifier))
    }

    /// [`on`](LazyMediaKeys::on) for a player with no status line (`prestissimo --headless`): `log` gets
    /// one line for either failure, a failed start or SMTC not coming up on the thread
    /// afterwards, and the status line gets nothing.
    pub fn logging(notifier: Notifier, log: impl Fn(&str) + Clone + Send + 'static) -> LazyMediaKeys {
        LazyMediaKeys::logging_in(notifier, log, Shared::default)
    }

    fn logging_in(notifier: Notifier, log: impl Fn(&str) + Clone + Send + 'static, shared: fn() -> Shared) -> LazyMediaKeys {
        LazyMediaKeys::new(move || {
            let report = {
                let log = log.clone();
                move |why: String| log(&format!("media keys are off: SMTC did not come up: {why}"))
            };
            start_in(notifier, Box::new(report), shared()).inspect_err(|e| log(&format!("media keys are off: {e:#}")))
        })
    }

    /// [`MediaKeys::update`], for every pass of a UI loop. While nothing is in the player and
    /// nothing has been, it does nothing at all (no thread, no window, no media session); the
    /// first time something is, it starts the media keys and shows it. Returns why starting
    /// failed, once: the media keys then stay off.
    pub fn update(&mut self, now: Option<&NowPlaying>) -> Option<anyhow::Error> {
        match &self.state {
            Lazy::Running(keys) => {
                keys.update(now);
                return None;
            }
            Lazy::Waiting(_) if now.is_some() => {}
            Lazy::Waiting(_) | Lazy::Off => return None,
        }
        let Lazy::Waiting(start) = std::mem::replace(&mut self.state, Lazy::Off) else { return None };
        match start() {
            Ok(keys) => {
                keys.update(now);
                self.state = Lazy::Running(keys);
                None
            }
            Err(e) => Some(e),
        }
    }

    /// The media keys once started; None before the first song and after a failed start.
    pub fn running(&self) -> Option<&MediaKeys> {
        match &self.state {
            Lazy::Running(keys) => Some(keys),
            Lazy::Waiting(_) | Lazy::Off => None,
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::{lock, Report, Shared, Shown, Status};
    use crate::inbox::{MediaKey, Notifier, Update};
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use windows::core::{w, HSTRING};
    use windows::Foundation::{TimeSpan, TypedEventHandler};
    use windows::Media::{
        MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls, SystemMediaTransportControlsButton,
        SystemMediaTransportControlsButtonPressedEventArgs, SystemMediaTransportControlsTimelineProperties,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::WinRT::{ISystemMediaTransportControlsInterop, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW, TranslateMessage, MSG, WM_APP,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    pub(super) use windows::Win32::UI::WindowsAndMessaging::WM_QUIT;
    /// "Changes are waiting in the channel."
    pub(super) const WM_SHOW: u32 = WM_APP + 1;

    pub(super) fn post(window: isize, msg: u32) -> bool {
        unsafe { PostMessageW(Some(HWND(window as *mut core::ffi::c_void)), msg, WPARAM(0), LPARAM(0)) }.is_ok()
    }

    /// `done` is dropped when the thread ends, however it ends. `report` gets why SMTC did not
    /// come up, should it not.
    pub(super) fn spawn(
        notifier: Notifier,
        rx: Receiver<Option<Shown>>,
        shared: Arc<Shared>,
        done: Sender<()>,
        report: Report,
    ) -> anyhow::Result<JoinHandle<()>> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("media-keys".into()).spawn(move || {
            let _done = done;
            run(notifier, rx, &shared, ready_tx, report)
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(thread),
            Ok(Err(e)) => {
                let _ = thread.join();
                anyhow::bail!("media keys: {e}")
            }
            Err(_) => {
                let _ = thread.join();
                anyhow::bail!("media keys: the thread stopped before its window existed")
            }
        }
    }

    fn run(notifier: Notifier, rx: Receiver<Option<Shown>>, shared: &Shared, ready: SyncSender<Result<(), String>>, report: Report) {
        // A multithreaded apartment: SMTC calls the button handler on a thread of its choosing,
        // and nothing here needs a single-threaded one.
        let com = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        match create_window() {
            Ok(hwnd) => {
                *lock(&shared.window) = Some(hwnd.0 as isize);
                let _ = ready.send(Ok(()));
                drop(ready);
                let overlay = match shared.overlay_fails() {
                    Some(why) => Err(why),
                    None => Overlay::new(hwnd, notifier).map_err(|e| e.to_string()),
                };
                match overlay {
                    // The overlay is left (and the handler removed) when it drops, at the end of
                    // this arm: before the window goes.
                    Ok(mut overlay) => pump(&mut overlay, &rx, shared),
                    // To the status line, or to the headless player's log (see super::start).
                    Err(why) => report(why),
                }
                // No message may reach the handle from now on.
                *lock(&shared.window) = None;
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            Err(e) => {
                let _ = ready.send(Err(format!("creating its window failed: {e}")));
            }
        }
        if com {
            unsafe { RoUninitialize() };
        }
    }

    /// The window SMTC is tied to. A system class, so nothing to register: the window only
    /// stands for prestissimo and carries our wake-ups, which the loop handles before dispatching. It
    /// is never shown (no WS_VISIBLE, no ShowWindow), and as a tool window that cannot be
    /// activated it would stay out of the taskbar and Alt+Tab even if something showed it.
    fn create_window() -> windows::core::Result<HWND> {
        unsafe { CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("STATIC"), w!("prestissimo"), WS_POPUP, 0, 0, 0, 0, None, None, None, None) }
    }

    /// The thread's message loop. Blocks until a message comes: a change to show, WM_QUIT, or
    /// system traffic. GetMessageW returns 0 for WM_QUIT and -1 on failure; both end it.
    fn pump(overlay: &mut Overlay, rx: &Receiver<Option<Shown>>, shared: &Shared) {
        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            if msg.message == WM_SHOW {
                // Cleared before draining (and a swap, so the drain sees every change sent before
                // the flag was last set): a change sent after the drain posts a new wake-up.
                shared.pending.swap(false, Ordering::AcqRel);
                if let Some(latest) = rx.try_iter().last() {
                    if overlay.show(latest.as_ref()).is_ok() {
                        shared.applied.fetch_add(1, Ordering::Relaxed);
                    } else {
                        // The overlay may now show anything: the UI side sends the current state
                        // again on its next update, changed or not.
                        shared.resync.store(true, Ordering::Release);
                    }
                }
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// The SMTC buttons prestissimo answers to.
    pub(super) fn media_key(button: SystemMediaTransportControlsButton) -> Option<MediaKey> {
        Some(match button {
            SystemMediaTransportControlsButton::Play => MediaKey::Play,
            SystemMediaTransportControlsButton::Pause => MediaKey::Pause,
            SystemMediaTransportControlsButton::Stop => MediaKey::Stop,
            SystemMediaTransportControlsButton::Next => MediaKey::Next,
            SystemMediaTransportControlsButton::Previous => MediaKey::Previous,
            _ => return None,
        })
    }

    /// SMTC time: 100 ns units. NaN and negatives count as 0.
    pub(super) fn span(seconds: f64) -> TimeSpan {
        TimeSpan { Duration: (seconds.max(0.0) * 10_000_000.0) as i64 }
    }

    fn timeline(position: f64, duration: f64) -> windows::core::Result<SystemMediaTransportControlsTimelineProperties> {
        let t = SystemMediaTransportControlsTimelineProperties::new()?;
        t.SetStartTime(span(0.0))?;
        t.SetEndTime(span(duration))?;
        t.SetPosition(span(if duration > 0.0 { position.min(duration) } else { position }))?;
        Ok(t)
    }

    struct Overlay {
        controls: SystemMediaTransportControls,
        token: i64,
        /// What the overlay shows now; None for nothing.
        on_screen: Option<Shown>,
    }

    impl Overlay {
        fn new(hwnd: HWND, notifier: Notifier) -> windows::core::Result<Overlay> {
            let interop = windows::core::factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
            let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }?;
            controls.SetIsPlayEnabled(true)?;
            controls.SetIsPauseEnabled(true)?;
            controls.SetIsStopEnabled(true)?;
            controls.SetIsNextEnabled(true)?;
            controls.SetIsPreviousEnabled(true)?;
            let handler = TypedEventHandler::<SystemMediaTransportControls, SystemMediaTransportControlsButtonPressedEventArgs>::new(
                move |_, args| {
                    if let Some(key) = args.as_ref().and_then(|a| a.Button().ok()).and_then(media_key) {
                        notifier.send(Update::MediaKey(key));
                    }
                    Ok(())
                },
            );
            let token = controls.ButtonPressed(&handler)?;
            let mut overlay = Overlay { controls, token, on_screen: None };
            overlay.show(None)?;
            overlay.controls.SetIsEnabled(true)?;
            Ok(overlay)
        }

        /// Shows a song (title, artist, album, status, timeline), or nothing: status Stopped and
        /// an empty display.
        fn show(&mut self, shown: Option<&Shown>) -> windows::core::Result<()> {
            // Forgotten until this succeeds: after a failure part way through, the next call
            // sets everything again, the display included.
            let before = self.on_screen.take();
            let c = &self.controls;
            let Some(s) = shown else {
                c.SetPlaybackStatus(MediaPlaybackStatus::Stopped)?;
                let d = c.DisplayUpdater()?;
                d.ClearAll()?;
                d.Update()?;
                c.UpdateTimelineProperties(&timeline(0.0, 0.0)?)?;
                return Ok(());
            };
            let same_song = before.as_ref().is_some_and(|o| o.title == s.title && o.artist == s.artist && o.album == s.album);
            if !same_song {
                let d = c.DisplayUpdater()?;
                d.SetType(MediaPlaybackType::Music)?;
                let m = d.MusicProperties()?;
                m.SetTitle(&HSTRING::from(s.title.as_str()))?;
                m.SetArtist(&HSTRING::from(s.artist.as_str()))?;
                m.SetAlbumTitle(&HSTRING::from(s.album.as_str()))?;
                d.Update()?;
            }
            // The position before the status: the overlay moves it along from the moment the
            // status says playing.
            c.UpdateTimelineProperties(&timeline(s.position, s.duration)?)?;
            c.SetPlaybackStatus(match s.status {
                Status::Playing => MediaPlaybackStatus::Playing,
                Status::Paused => MediaPlaybackStatus::Paused,
                Status::Stopped => MediaPlaybackStatus::Stopped,
            })?;
            self.on_screen = Some(s.clone());
            Ok(())
        }
    }

    impl Drop for Overlay {
        fn drop(&mut self) {
            let _ = self.controls.RemoveButtonPressed(self.token);
            let _ = self.controls.SetPlaybackStatus(MediaPlaybackStatus::Closed);
            let _ = self.controls.SetIsEnabled(false);
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{Report, Shared, Shown};
    use crate::inbox::Notifier;
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    pub(super) const WM_QUIT: u32 = 0x0012;
    pub(super) const WM_SHOW: u32 = 0x8001;

    pub(super) fn post(_window: isize, _msg: u32) -> bool {
        false
    }

    pub(super) fn spawn(
        _notifier: Notifier,
        _rx: Receiver<Option<Shown>>,
        _shared: Arc<Shared>,
        _done: Sender<()>,
        _report: Report,
    ) -> anyhow::Result<JoinHandle<()>> {
        anyhow::bail!("media keys need Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(i: usize) -> SongInfo {
        SongInfo {
            catalog_id: Some(format!("c{i}")),
            name: format!("Song {i}"),
            artist: format!("Artist {}", i % 7),
            album: format!("Album {}", i / 10),
            duration_ms: 240_000,
        }
    }

    fn np(song: &SongInfo, state: &str, position: f64) -> NowPlaying {
        NowPlaying { song: song.clone(), state: state.into(), position, duration: 240.0, volume_percent: 50 }
    }

    fn secs(t0: Instant, s: f64) -> Instant {
        t0 + Duration::from_secs_f64(s)
    }

    #[test]
    fn dedup_forwards_each_real_change_once() {
        let (a, b) = (song(1), song(2));
        let t0 = Instant::now();
        let mut d = Dedup::default();
        assert_eq!(d.check(None, t0), None, "the overlay starts empty");
        let first = d.check(Some(&np(&a, "loading", 0.0)), t0).expect("a new song");
        assert_eq!(first.as_ref().map(|s| (s.title.as_str(), s.status)), Some(("Song 1", Status::Playing)));
        assert_eq!(d.check(Some(&np(&a, "loading", 0.0)), secs(t0, 3.0)), None, "a long load is not a jump");
        assert!(d.check(Some(&np(&a, "playing", 0.0)), secs(t0, 3.0)).is_some(), "loading to playing");
        // The progress bar at 4 Hz, the volume, a report a second late: all things the overlay has.
        for i in 1..=40 {
            let mut n = np(&a, "playing", i as f64 * 0.25);
            n.volume_percent = (i * 2) as u8;
            assert_eq!(d.check(Some(&n), secs(t0, 3.0 + i as f64 * 0.25)), None, "tick {i}");
        }
        assert_eq!(d.check(Some(&np(&a, "playing", 9.0)), secs(t0, 13.0)), None, "a second behind is no jump");
        // Seeks, forward and back (the arrow keys move 5 s).
        let seek = d.check(Some(&np(&a, "playing", 40.0)), secs(t0, 13.0)).expect("a seek forward");
        assert_eq!(seek.map(|s| s.position), Some(40.0));
        assert!(d.check(Some(&np(&a, "playing", 35.25)), secs(t0, 13.25)).is_some(), "a seek back");
        // Paused for an hour: the position stays, and so does the overlay.
        let paused = d.check(Some(&np(&a, "paused", 36.0)), secs(t0, 14.0)).expect("paused");
        assert_eq!(paused.map(|s| s.status), Some(Status::Paused));
        assert_eq!(d.check(Some(&np(&a, "paused", 36.0)), secs(t0, 3614.0)), None);
        assert!(d.check(Some(&np(&a, "playing", 36.0)), secs(t0, 3614.0)).is_some(), "resumed");
        // The engine's duration replaces the catalogue's: a fraction of a second is the same.
        let mut n = np(&a, "playing", 36.5);
        n.duration = 240.4;
        assert_eq!(d.check(Some(&n), secs(t0, 3614.5)), None);
        n.duration = 200.0;
        assert!(d.check(Some(&n), secs(t0, 3614.5)).is_some(), "a different duration");
        // The next song, then nothing.
        assert!(d.check(Some(&np(&b, "loading", 0.0)), secs(t0, 3615.0)).is_some());
        assert_eq!(d.check(None, secs(t0, 3616.0)), Some(None), "cleared once");
        assert_eq!(d.check(None, secs(t0, 3617.0)), None);
        assert!(d.check(Some(&np(&b, "stopped", 0.0)), secs(t0, 3618.0)).is_some(), "a stopped song shows");
    }

    #[test]
    fn dedup_after_a_resync_forwards_the_next_state_once_even_unchanged() {
        let a = song(1);
        let t0 = Instant::now();
        let mut d = Dedup::default();
        assert!(d.check(Some(&np(&a, "playing", 5.0)), t0).is_some());
        assert_eq!(d.check(Some(&np(&a, "playing", 6.0)), secs(t0, 1.0)), None);
        // The overlay failed to take it: where the song is now goes again, once.
        d.resync();
        let again = d.check(Some(&np(&a, "playing", 7.0)), secs(t0, 2.0)).expect("forwarded again");
        assert_eq!(again.map(|s| (s.status, s.position)), Some((Status::Playing, 7.0)));
        assert_eq!(d.check(Some(&np(&a, "playing", 7.25)), secs(t0, 2.25)), None, "then dedup as before");
        // Nothing playing: a failed clear is sent again too.
        assert_eq!(d.check(None, secs(t0, 3.0)), Some(None));
        assert_eq!(d.check(None, secs(t0, 3.0)), None);
        d.resync();
        assert_eq!(d.check(None, secs(t0, 4.0)), Some(None), "the clear goes again");
        assert_eq!(d.check(None, secs(t0, 5.0)), None);
        // A resync then a real change: one forward, not two.
        d.resync();
        assert!(d.check(Some(&np(&a, "paused", 7.0)), secs(t0, 6.0)).is_some());
        assert_eq!(d.check(Some(&np(&a, "paused", 7.0)), secs(t0, 7.0)), None);
    }

    #[test]
    fn shown_maps_states_and_falls_back_to_the_catalogue_duration() {
        assert_eq!(Status::of("playing"), Status::Playing);
        assert_eq!(Status::of("loading"), Status::Playing);
        assert_eq!(Status::of("paused"), Status::Paused);
        assert_eq!(Status::of("stopped"), Status::Stopped);
        assert_eq!(Status::of("anything else"), Status::Stopped);
        let mut n = np(&song(3), "paused", f64::NAN);
        n.duration = 0.0;
        let s = Shown::of(&n);
        assert_eq!((s.title.as_str(), s.artist.as_str(), s.album.as_str()), ("Song 3", "Artist 3", "Album 0"));
        assert_eq!((s.status, s.position, s.duration), (Status::Paused, 0.0, 240.0));
    }

    #[test]
    fn a_50000_update_storm_forwards_once_per_real_change_and_stays_cheap() {
        // Largest plausible input: about 3.5 hours of playback at the 4 Hz tick, with a real
        // change every 1,000 updates (next song, seek, pause, resume), a report almost a second
        // off now and then, and the volume moving all the time.
        let songs: Vec<SongInfo> = (0..60).map(song).collect();
        let t0 = Instant::now();
        let mut d = Dedup::default();
        let (mut forwards, mut changes) = (0u32, 0u32);
        let (mut current, mut state, mut pos) = (0usize, "playing", 0.0f64);
        let started = Instant::now();
        for k in 0..50_000u64 {
            let at = t0 + Duration::from_millis(250 * k);
            let mut real = k == 0;
            if k > 0 && k % 1000 == 0 {
                real = true;
                match (k / 1000) % 4 {
                    0 => (current, pos) = (current + 1, 0.0),
                    1 => pos += 30.0,
                    2 => state = "paused",
                    _ => state = "playing",
                }
            } else if k > 0 && state == "playing" {
                pos += 0.25;
            }
            let late = if k % 7 == 3 { -0.9 } else { 0.0 };
            let now = NowPlaying {
                song: songs[current].clone(),
                state: state.into(),
                position: pos + late,
                duration: 3600.0,
                volume_percent: (k % 101) as u8,
            };
            forwards += d.check(Some(&now), at).is_some() as u32;
            changes += real as u32;
        }
        let took = started.elapsed();
        assert_eq!(changes, 50);
        assert_eq!(forwards, changes, "exactly one forward per real change");
        assert!(took < Duration::from_millis(250), "50,000 updates took {took:?}");
    }

    fn detached() -> (MediaKeys, Receiver<Option<Shown>>) {
        MediaKeys::detached()
    }

    /// [`MediaKeys`] whose thread is `body` (given the sender that marks its end) and that has
    /// no window, like a thread whose window is gone: dropping them waits for the thread.
    fn with_thread(body: impl FnOnce(Sender<()>) + Send + 'static) -> MediaKeys {
        let (tx, _) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let thread = std::thread::spawn(move || body(done_tx));
        MediaKeys { dedup: Mutex::default(), tx, shared: Arc::new(Shared::default()), thread: Some(thread), done: Mutex::new(done) }
    }

    #[test]
    fn dropping_waits_for_the_thread_at_most_stop_wait() {
        // A thread that ends at once (as the real one does on WM_QUIT) is joined at once.
        let ended = Arc::new(AtomicBool::new(false));
        let keys = {
            let ended = ended.clone();
            with_thread(move |_done| ended.store(true, Ordering::Release))
        };
        let t = Instant::now();
        drop(keys);
        let quick = t.elapsed();
        assert!(ended.load(Ordering::Acquire), "joined: the thread has finished");
        assert!(quick < Duration::from_millis(250), "drop took {quick:?}");
        // A thread stuck in a Windows call: dropping gives up after STOP_WAIT and leaves it.
        let (release, stuck) = mpsc::channel::<()>();
        let keys = with_thread(move |_done| {
            let _ = stuck.recv();
        });
        let t = Instant::now();
        drop(keys);
        let waited = t.elapsed();
        let _ = release.send(()); // lets the detached thread end
        assert!(waited >= STOP_WAIT && waited < STOP_WAIT + Duration::from_millis(250), "drop took {waited:?}");
    }

    #[test]
    fn lazy_media_keys_start_with_the_first_song_and_report_a_failed_start_once() {
        let starts = Arc::new(AtomicU64::new(0));
        let (keys, rx) = detached();
        let mut lazy = {
            let starts = starts.clone();
            LazyMediaKeys::new(move || {
                starts.fetch_add(1, Ordering::Relaxed);
                Ok(keys)
            })
        };
        // Largest plausible idle stretch: 50,000 loop passes with nothing in the player.
        let t = Instant::now();
        for _ in 0..50_000 {
            assert!(lazy.update(None).is_none());
        }
        let idle = t.elapsed();
        assert_eq!(starts.load(Ordering::Relaxed), 0, "nothing playing: no media session");
        assert!(lazy.running().is_none());
        assert!(idle < Duration::from_millis(50), "50,000 idle passes took {idle:?}");
        let now = np(&song(1), "loading", 0.0);
        assert!(lazy.update(Some(&now)).is_none());
        assert_eq!(starts.load(Ordering::Relaxed), 1, "started by the first song");
        assert!(lazy.running().is_some());
        assert_eq!(rx.try_iter().map(|s| s.map(|s| s.title)).collect::<Vec<_>>(), [Some("Song 1".to_string())], "and shown in the same call");
        lazy.update(Some(&now));
        lazy.update(None);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [None], "then every change, as MediaKeys::update");
        assert_eq!(starts.load(Ordering::Relaxed), 1);

        let mut failing = LazyMediaKeys::new(|| Err(anyhow::anyhow!("no window today")));
        assert!(failing.update(None).is_none(), "not tried while nothing plays");
        let err = failing.update(Some(&now)).expect("the first song tries, and says why it failed");
        assert!(format!("{err:#}").contains("no window today"), "{err:#}");
        assert!(failing.update(Some(&now)).is_none(), "reported once, not retried");
        assert!(failing.running().is_none());
    }

    #[test]
    fn update_on_every_loop_pass_forwards_only_changes_and_stays_cheap() {
        let (keys, rx) = detached();
        let songs: Vec<SongInfo> = (0..6).map(song).collect();
        keys.update(None);
        assert!(rx.try_recv().is_err(), "nothing playing at startup is what the overlay shows");
        // Largest plausible input: 50,000 loop passes (redraws, keys, ticks) over a paused song
        // that changes five times, as `App::now_playing` builds it each pass.
        let t = Instant::now();
        for k in 0..50_000usize {
            let now = np(&songs[k / 10_000], "paused", 12.0);
            keys.update(Some(&now));
        }
        keys.update(None);
        let took = t.elapsed();
        let got: Vec<Option<Shown>> = rx.try_iter().collect();
        assert_eq!(got.len(), 6, "five songs, then nothing");
        assert_eq!(got[4].as_ref().map(|s| s.title.as_str()), Some("Song 4"));
        assert_eq!(got[5], None);
        assert!(!keys.shared.pending.load(Ordering::Acquire), "no window to wake: the next change retries");
        assert!(took < Duration::from_millis(250), "50,000 updates took {took:?}");
        drop(keys); // no thread: returns at once
    }

    #[test]
    fn a_change_the_overlay_failed_to_take_is_forwarded_again_once() {
        let (keys, rx) = detached();
        let now = np(&song(1), "paused", 12.0);
        keys.update(Some(&now));
        keys.update(Some(&now));
        assert_eq!(rx.try_iter().count(), 1);
        // The window thread failed to show it: the same state goes again, once.
        keys.shared.resync.store(true, Ordering::Release);
        keys.update(Some(&now));
        keys.update(Some(&now));
        let again: Vec<Option<Shown>> = rx.try_iter().collect();
        assert_eq!(again.len(), 1, "{again:?}");
        assert_eq!(again[0].as_ref().map(|s| (s.title.as_str(), s.status, s.position)), Some(("Song 1", Status::Paused, 12.0)));
        assert!(!keys.shared.resync.load(Ordering::Acquire), "the flag was taken");
        // A clear the overlay failed to take goes again too.
        keys.update(None);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![None]);
        keys.shared.resync.store(true, Ordering::Release);
        keys.update(None);
        keys.update(None);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![None], "the clear goes again, once");
        // With no window to wake, a forward never asks for a resync: nothing could show it.
        keys.update(Some(&now));
        assert!(!keys.shared.resync.load(Ordering::Acquire));
        assert_eq!(rx.try_iter().count(), 1);
    }

    /// The real thread and its (hidden) window, with SMTC failing to come up before anything
    /// registers with it: no media session, nothing shown.
    #[cfg(windows)]
    fn smtc_fails() -> Shared {
        Shared { fail_overlay: Some("SMTC is not there today".into()), ..Shared::default() }
    }

    /// [`LazyMediaKeys::logging`], as `prestissimo --headless` starts them: the failure goes to its log
    /// (here a channel standing for headless.log), and nothing to the status line nobody reads.
    #[cfg(windows)]
    #[test]
    fn smtc_failing_after_start_reaches_the_headless_log_once() {
        let (n, inbox) = crate::inbox::inbox();
        let (log, logged) = mpsc::channel::<String>();
        let log = move |line: &str| {
            let _ = log.send(line.to_string());
        };
        let mut lazy = LazyMediaKeys::logging_in(n, log, smtc_fails);
        let t = Instant::now();
        assert!(lazy.update(Some(&np(&song(1), "paused", 0.0))).is_none(), "the window came up: start itself succeeded");
        let started = t.elapsed();
        assert!(lazy.running().is_some());
        let line = logged.recv_timeout(Duration::from_secs(5)).expect("the SMTC failure reaches the log");
        assert_eq!(line, "media keys are off: SMTC did not come up: SMTC is not there today");
        // Largest plausible run after that: 50,000 loop passes, every one a change, each costing
        // next to nothing with the thread gone, and none reported again.
        let t = Instant::now();
        for k in 0..50_000usize {
            lazy.update(Some(&np(&song(k / 2), if k % 2 == 0 { "playing" } else { "paused" }, 0.0)));
        }
        let passes = t.elapsed();
        let t = Instant::now();
        drop(lazy);
        let dropped = t.elapsed();
        assert_eq!(logged.try_iter().collect::<Vec<_>>(), Vec::<String>::new(), "reported once");
        assert!(inbox.try_recv().is_none(), "nothing for a status line nobody reads");
        eprintln!("start {started:?}, 50,000 passes {passes:?}, drop {dropped:?}");
        assert!(started < Duration::from_millis(250), "start took {started:?}");
        assert!(passes < Duration::from_millis(250), "50,000 passes took {passes:?}");
        assert!(dropped < Duration::from_millis(250), "drop took {dropped:?}");
    }

    /// [`start`] (the TUI): the reason goes to the status line instead.
    #[cfg(windows)]
    #[test]
    fn smtc_failing_after_start_shows_on_the_status_line_through_start() {
        let (n, inbox) = crate::inbox::inbox();
        let keys = start_in(n.clone(), status_report(n), smtc_fails()).expect("the window came up");
        // Waits for the thread (it ends by itself once SMTC failed), so the report is in.
        drop(keys);
        let updates: Vec<String> = std::iter::from_fn(|| inbox.try_recv())
            .map(|u| match u {
                crate::inbox::Update::Status(s) => s,
                other => format!("not a status: {other:?}"),
            })
            .collect();
        assert_eq!(updates, ["Media keys are unavailable: SMTC is not there today"]);
    }

    #[cfg(windows)]
    #[test]
    fn smtc_buttons_map_to_media_keys_and_time_to_100_ns_units() {
        use crate::inbox::MediaKey;
        use windows::Media::SystemMediaTransportControlsButton as B;
        assert_eq!(platform::media_key(B::Play), Some(MediaKey::Play));
        assert_eq!(platform::media_key(B::Pause), Some(MediaKey::Pause));
        assert_eq!(platform::media_key(B::Stop), Some(MediaKey::Stop));
        assert_eq!(platform::media_key(B::Next), Some(MediaKey::Next));
        assert_eq!(platform::media_key(B::Previous), Some(MediaKey::Previous));
        for b in [B::Record, B::FastForward, B::Rewind, B::ChannelUp, B::ChannelDown] {
            assert_eq!(platform::media_key(b), None, "{b:?}");
        }
        assert_eq!(platform::span(1.5).Duration, 15_000_000);
        assert_eq!(platform::span(-3.0).Duration, 0);
        assert_eq!(platform::span(f64::NAN).Duration, 0);
    }

    /// Registers this test process with the Windows media overlay for a moment, in paused and
    /// stopped states only (a session that says it plays could take the media keys from another
    /// app meanwhile). It never presses a media key and never shows a window.
    #[cfg(windows)]
    #[test]
    #[ignore = "registers this process with the Windows media overlay for a moment"]
    fn smoke_start_update_and_drop_with_the_window_hidden() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW};
        let (n, inbox) = crate::inbox::inbox();
        let t = Instant::now();
        let keys = start(n).expect("media keys start");
        let started = t.elapsed();
        let window = (*lock(&keys.shared.window)).expect("the window exists once start returns");
        let hwnd = HWND(window as *mut core::ffi::c_void);

        // One change at a time, each waited for (bounded): `applied` counts only changes SMTC
        // took without an error, so reaching n proves every path so far ran on real SMTC.
        let applied = |n: u64| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while keys.shared.applied.load(Ordering::Relaxed) < n && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            keys.shared.applied.load(Ordering::Relaxed)
        };
        let (a, b) = (song(1), song(2));
        keys.update(Some(&np(&a, "paused", 10.0)));
        assert_eq!(applied(1), 1, "song a, paused: display, timeline and status, once SMTC is up");
        let ready = t.elapsed();
        keys.update(Some(&np(&a, "paused", 60.0)));
        assert_eq!(applied(2), 2, "a seek: the timeline only");
        keys.update(Some(&np(&b, "stopped", 0.0)));
        assert_eq!(applied(3), 3, "song b, stopped");
        keys.update(None);
        assert_eq!(applied(4), 4, "nothing playing: Stopped, an empty display and timeline");
        assert!(!keys.shared.resync.load(Ordering::Acquire), "no change failed");
        assert!(lock(&keys.shared.window).is_some(), "SMTC came up: the thread still runs");
        assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool(), "never shown");
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0, "no taskbar or Alt+Tab entry");

        let t = Instant::now();
        drop(keys);
        let stopped = t.elapsed();
        let updates: Vec<String> = std::iter::from_fn(|| inbox.try_recv()).map(|u| format!("{u:?}")).collect();
        assert!(updates.is_empty(), "no status (SMTC came up) and no media key: {updates:?}");
        eprintln!("start {started:?}, SMTC up and first change shown {ready:?}, drop {stopped:?}");
        assert!(started < Duration::from_millis(250), "start took {started:?}");
        assert!(stopped < Duration::from_secs(1), "drop took {stopped:?}");
    }
}
