//! The link to the playback engine: [`EngineLink`], the real [`ProcessEngine`] that drives the
//! `prestissimo-engine serve` child process, and [`RecordingEngine`] for tests.
//!
//! The engine exits by itself when idle, so [`ProcessEngine`] starts it only when something has to
//! play: a `Play` on a stopped engine starts a fresh one; other commands to a stopped engine are
//! dropped (the volume is remembered and replayed at the next start). The app learns that the
//! engine went away from its `Exiting` event, which this link synthesises if the process ends
//! without sending one, and that a fresh process took over from [`EngineLink::generation`].
//!
//! Nothing here blocks the UI thread: starting the process (CreateProcess, rotating and opening
//! the log), writing its stdin, reading its stdout and finally reaping it all happen on threads
//! of their own. `send` only queues a line.
//!
//! A hung engine (alive, but silent while it owes an answer) is killed by a watchdog thread per
//! process (see [`Watch`]): the `Exiting` the link then makes up says [`HUNG`], and the app's
//! restart-once logic takes it from there. What it owes: a first word after its start-up
//! ([`START_LIMIT`]), some answer to a Play ([`ANSWER_LIMIT`]), the start of a Play's song
//! ([`PLAY_LIMIT`]), positions while it plays ([`POSITION_LIMIT`]), and its end once it announced
//! its exit ([`EXIT_LIMIT`]). The watchdog sleeps without a deadline while nothing is due, so an
//! idle engine costs no wake-ups.

use prestissimo_protocol::{Command, Event};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Called from a background thread whenever an engine event is ready.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

pub trait EngineLink {
    fn send(&mut self, cmd: Command) -> Result<()>;
    /// The next event, without blocking.
    fn try_recv(&mut self) -> Option<Event>;
    /// Asks the link to call `waker` whenever an event becomes ready, so the UI loop can sleep
    /// until input or an event arrives. Returns false when the link cannot (the loop then polls
    /// `try_recv` at the tick rate while the engine is up).
    fn set_waker(&mut self, _waker: Waker) -> bool {
        false
    }
    /// Counts the engine processes the link has started. A change tells the app that a fresh
    /// process, which knows nothing of earlier commands such as Prefetch, took over (even when
    /// the old process's `Exiting` never reached the app).
    fn generation(&self) -> u64 {
        0
    }
}

impl<T: EngineLink + ?Sized> EngineLink for Box<T> {
    fn send(&mut self, cmd: Command) -> Result<()> {
        (**self).send(cmd)
    }
    fn try_recv(&mut self) -> Option<Event> {
        (**self).try_recv()
    }
    fn set_waker(&mut self, waker: Waker) -> bool {
        (**self).set_waker(waker)
    }
    fn generation(&self) -> u64 {
        (**self).generation()
    }
}

/// Records every command and hands out queued events: for tests and audio-less runs.
#[derive(Debug, Default)]
pub struct RecordingEngine {
    pub sent: Vec<Command>,
    pub events: VecDeque<Event>,
    /// When set, `send` fails with this message.
    pub fail_with: Option<String>,
    /// What [`EngineLink::generation`] reports: bump it to act out a fresh engine process.
    pub generation: u64,
}

impl RecordingEngine {
    pub fn take_sent(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.sent)
    }
}

impl EngineLink for RecordingEngine {
    fn send(&mut self, cmd: Command) -> Result<()> {
        if let Some(msg) = &self.fail_with {
            anyhow::bail!("{msg}");
        }
        self.sent.push(cmd);
        Ok(())
    }

    fn try_recv(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    fn generation(&self) -> u64 {
        self.generation
    }
}

/// Engine log files rotate past this size, at spawn time.
const LOG_ROTATE_BYTES: u64 = 4 << 20;
/// How long an engine with its end of input (or that announced its exit) gets to exit by itself
/// before it is killed.
const EXIT_GRACE: Duration = Duration::from_millis(500);
/// How much longer than [`EXIT_GRACE`] dropping the link waits before it kills the engine itself
/// (only needed when the process thread is stuck writing to an engine that stopped reading).
const DROP_MARGIN: Duration = Duration::from_millis(250);
/// A Play to an engine that has spoken already, and no event at all within this, means a hung
/// engine. Generous: the engine answers a Play with Loading at once.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(20);
/// A fresh engine's first word (Ready) comes after its start-up, which waits for the network: the
/// storefront check and, when the cached developer token is stale, a fresh one from the web
/// player's page and script (each request bounded at 30 s by prestissimo-apple, and the check made twice
/// then). Until it has said anything, this is its limit instead of [`ANSWER_LIMIT`].
pub const START_LIMIT: Duration = Duration::from_secs(180);
/// A Play's song starts (Playing), fails (Error), or waits for speakers (NoOutputDevice) within
/// this, Loading aside: preparing it takes at most about 110 s (stream lookup 30 s, playlist 30 s,
/// license request 15 s, license 30 s, key 5 s, each bounded), plus the pipeline's start.
/// Counted from the engine's first word for a Play that started it.
pub const PLAY_LIMIT: Duration = Duration::from_secs(150);
/// An engine whose last report was that it plays sends a Position four times a second: none for
/// this long means a hung engine.
pub const POSITION_LIMIT: Duration = Duration::from_secs(10);
/// An engine that announced its exit ends within this (it gives its own teardown 3 s), or it is
/// killed: an engine left running keeps PlayReady's display-polling thread with it.
pub const EXIT_LIMIT: Duration = Duration::from_secs(5);
/// The reason of the `Exiting` the link makes up for an engine its watchdog killed.
pub const HUNG: &str = "hung";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long the watchdog lets an engine stay silent while it owes something.
#[derive(Clone, Copy, Debug)]
struct Limits {
    answer: Duration,
    start: Duration,
    play: Duration,
    position: Duration,
    exit: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { answer: ANSWER_LIMIT, start: START_LIMIT, play: PLAY_LIMIT, position: POSITION_LIMIT, exit: EXIT_LIMIT }
    }
}

#[cfg(test)]
impl Limits {
    /// Every limit `d` (the tests then lengthen the ones they do not test).
    fn all(d: Duration) -> Limits {
        Limits { answer: d, start: d, play: d, position: d, exit: d }
    }
}

/// The hung-engine watchdog of one engine process: what the engine owes and by when. The link
/// tells it what it sends ([`Watch::sent`], before the line goes out, so an answer can never
/// come first) and the reader what the engine says ([`Watch::heard`]); its thread
/// ([`Watch::run`]) sleeps on the condvar with a deadline while something is due, and without
/// one otherwise.
pub(crate) struct Watch {
    state: Mutex<WatchState>,
    cv: Condvar,
    limits: Limits,
    /// How often the watchdog thread woke up (the tests count them).
    wakes: AtomicU64,
}

#[derive(Debug, Default)]
struct WatchState {
    /// A Play (or a Warm that started the engine) went out and no event has come since: some
    /// event is due by then.
    answer_due: Option<Instant>,
    /// A Play went out and its song has neither started, failed nor found no speakers: that is
    /// due by then (the song's id alongside).
    play_due: Option<(Instant, String)>,
    /// The engine last reported that it plays: its next Position is due by then.
    position_due: Option<Instant>,
    /// The engine announced its exit: its output ends by then.
    exit_due: Option<Instant>,
    /// The engine has said something (so its start-up is over).
    spoke: bool,
    /// The deadline the watchdog thread sleeps towards; None while it sleeps without one (or
    /// has not started).
    sleeping_until: Option<Instant>,
    /// The process is gone or let go: the watchdog thread ends.
    finished: bool,
    /// The watchdog killed the engine for its silence.
    hung: bool,
}

impl WatchState {
    fn due(&self) -> Option<Instant> {
        [self.answer_due, self.play_due.as_ref().map(|(at, _)| *at), self.position_due, self.exit_due]
            .into_iter()
            .flatten()
            .min()
    }

    /// Whether an event about `id` (None: about the engine itself) answers the Play due.
    fn answers_play(&self, id: Option<&str>) -> bool {
        self.play_due.as_ref().is_some_and(|(_, asked)| id.is_none_or(|id| id == asked.as_str()))
    }
}

impl Watch {
    fn new(limits: Limits) -> Watch {
        Watch { state: Mutex::new(WatchState::default()), cv: Condvar::new(), limits, wakes: AtomicU64::new(0) }
    }

    /// Changes the state, then wakes the watchdog only if it must look sooner than it planned,
    /// stop waiting for a deadline that is gone, or leave. A deadline that only moved later (a
    /// Position while playing) it finds when it wakes at the earlier one.
    fn update(&self, change: impl FnOnce(&mut WatchState)) {
        let mut s = lock(&self.state);
        change(&mut s);
        let wake = s.finished
            || match (s.due(), s.sleeping_until) {
                (None, None) => false,
                (Some(due), Some(until)) => due < until,
                _ => true,
            };
        if wake {
            self.cv.notify_all();
        }
    }

    /// A command is about to go to the engine.
    pub(crate) fn sent(&self, cmd: &Command, now: Instant) {
        let Limits { answer, start, play, .. } = self.limits;
        let first_word = |s: &WatchState| now + if s.spoke { answer } else { start };
        match cmd {
            // Some event is due from the first one left unanswered; the song's start from the
            // latest Play (a new Play replaces the song being prepared).
            Command::Play { catalog_id, .. } => self.update(|s| {
                let due = first_word(s);
                s.answer_due.get_or_insert(due);
                // Before its first word the engine is still starting: the song's limit runs from
                // that word (see `heard`), so until then it is no sooner than start-up plus it.
                let play_due = now + play + if s.spoke { Duration::ZERO } else { start };
                s.play_due = Some((play_due, catalog_id.clone()));
            }),
            // A Warm that starts the engine is answered by its first word. To an engine that has
            // spoken it owes nothing: a warm-up that fails ends without a word.
            Command::Warm { .. } => self.update(|s| {
                if !s.spoke {
                    let due = first_word(s);
                    s.answer_due.get_or_insert(due);
                }
            }),
            // Positions stop after a Pause. A Stop also drops the song being prepared (and has
            // no answer); so does a Shutdown, answered by Exiting.
            Command::Pause => self.update(|s| s.position_due = None),
            Command::Stop | Command::Shutdown => self.update(|s| {
                s.position_due = None;
                s.play_due = None;
            }),
            _ => {}
        }
    }

    /// The engine said something.
    pub(crate) fn heard(&self, ev: &Event, now: Instant) {
        let Limits { play, position, exit, .. } = self.limits;
        self.update(|s| {
            if !s.spoke {
                s.spoke = true;
                // A Play that started the engine: its song is prepared only now that it is up.
                if let Some((due, _)) = s.play_due.as_mut() {
                    *due = now + play;
                }
            }
            s.answer_due = None;
            match ev {
                Event::Playing { catalog_id, .. } | Event::Position { catalog_id, .. } => {
                    s.position_due = Some(now + position);
                    if s.answers_play(Some(catalog_id.as_str())) {
                        s.play_due = None;
                    }
                }
                // About other songs: they leave playback as it was.
                Event::Prefetched { .. } | Event::Warmed { .. } => {}
                // Not playing (or not known to be: a harmless error leaves positions coming,
                // and the next one expects them again).
                Event::Paused { catalog_id, .. } | Event::Ended { catalog_id } => {
                    s.position_due = None;
                    if s.answers_play(Some(catalog_id.as_str())) {
                        s.play_due = None;
                    }
                }
                Event::Error { catalog_id, .. } => {
                    s.position_due = None;
                    if s.answers_play(catalog_id.as_deref()) {
                        s.play_due = None;
                    }
                }
                // Waiting for speakers is no hang, however long it takes.
                Event::NoOutputDevice => {
                    s.position_due = None;
                    s.play_due = None;
                }
                // Its output ends soon (an engine whose teardown hangs is killed).
                Event::Exiting { .. } => {
                    s.position_due = None;
                    s.play_due = None;
                    s.exit_due = Some(now + exit);
                }
                // Loading answers a Play at once, before any of the work: the song is still due.
                Event::Ready { .. } | Event::Loading { .. } => s.position_due = None,
            }
        });
    }

    /// The process is gone or let go: the watchdog thread ends.
    pub(crate) fn finish(&self) {
        self.update(|s| s.finished = true);
    }

    /// Whether the watchdog killed the engine.
    pub(crate) fn hung(&self) -> bool {
        lock(&self.state).hung
    }

    #[cfg(test)]
    pub(crate) fn wakes(&self) -> u64 {
        self.wakes.load(Ordering::Relaxed)
    }

    /// When some answer is due, and when the asked song's start (the tests check the deadlines
    /// themselves, not only the kills they lead to).
    #[cfg(test)]
    fn deadlines(&self) -> (Option<Instant>, Option<Instant>) {
        let s = lock(&self.state);
        (s.answer_due, s.play_due.as_ref().map(|(at, _)| *at))
    }

    /// The watchdog thread: sleeps until something is due, and calls `kill` once the engine has
    /// stayed silent past it. Returns after the kill or when the process is finished.
    pub(crate) fn run(&self, kill: impl FnOnce()) {
        let mut s = lock(&self.state);
        loop {
            if s.finished {
                return;
            }
            let now = Instant::now();
            match s.due() {
                Some(due) if due <= now => {
                    s.hung = true;
                    s.finished = true;
                    drop(s);
                    kill();
                    return;
                }
                Some(due) => {
                    s.sleeping_until = Some(due);
                    s = match self.cv.wait_timeout(s, due - now) {
                        Ok((g, _)) => g,
                        Err(e) => e.into_inner().0,
                    };
                }
                None => {
                    s.sleeping_until = None;
                    s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
                }
            }
            self.wakes.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// One protocol line, newline included.
fn line(cmd: &Command) -> String {
    let mut line = prestissimo_protocol::encode(cmd);
    line.push('\n');
    line
}

/// What to run.
struct Launch {
    program: PathBuf,
    args: Vec<OsString>,
    log: Option<PathBuf>,
}

impl Launch {
    fn stderr_sink(&self) -> Stdio {
        let Some(path) = &self.log else { return Stdio::null() };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
            let _ = std::fs::rename(path, path.with_extension("log.1"));
        }
        match OpenOptions::new().create(true).append(true).open(path) {
            Ok(f) => Stdio::from(f),
            Err(_) => Stdio::null(),
        }
    }

    fn start(&self) -> Result<(Child, ChildStdin, ChildStdout)> {
        let mut cmd = std::process::Command::new(&self.program);
        cmd.args(&self.args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(self.stderr_sink());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // No console of its own: the engine never touches the terminal the TUI draws on.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().with_context(|| format!("starting the engine {}", self.program.display()))?;
        // The engine (and the protected audio process it starts) dies with this process, however
        // this process ends: a closed window, Ctrl+C, Task Manager. Music never outlives the app.
        #[cfg(windows)]
        tie_to_this_process(&child);
        match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => Ok((child, stdin, stdout)),
            _ => {
                reap(&mut child);
                anyhow::bail!("starting the engine {}: no pipes to it", self.program.display())
            }
        }
    }
}

/// Waits for a child to exit (releasing its handle), killing it first if it is still running.
fn reap(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// One engine process, as the UI thread sees it.
struct Running {
    /// Lines for the process thread. Dropping it closes the engine's stdin once they are written.
    input: Option<Sender<String>>,
    /// False once the process announced its exit, its stdout closed, a write failed, or it could
    /// not be started.
    alive: Arc<AtomicBool>,
    /// The process once started, so dropping the link can kill it if its thread is stuck.
    child: Arc<Mutex<Option<Child>>>,
    /// Disconnects when the process thread has finished: the process has exited or was killed.
    done: Receiver<()>,
    /// Its hung-engine watchdog.
    watch: Arc<Watch>,
}

/// The thread that owns one engine process from start to reaping.
struct Process {
    launch: Arc<Launch>,
    generation: u64,
    tx: Sender<(u64, Event)>,
    waker: Arc<Mutex<Option<Waker>>>,
    alive: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    watch: Arc<Watch>,
}

impl Process {
    fn emit(&self, ev: Event) {
        if self.tx.send((self.generation, ev)).is_ok() {
            wake(&self.waker);
        }
    }

    /// Reports a process that never got going, in the app's terms: no song can play (a fatal
    /// error: the app then starts nothing by itself until the user plays something), and there
    /// is no engine.
    fn failed(&self, message: String) {
        self.alive.store(false, Ordering::Release);
        self.watch.finish();
        self.emit(Event::Error { catalog_id: None, message, fatal: true });
        self.emit(Event::Exiting { reason: "the engine did not start".into() });
    }

    fn run(self, lines: Receiver<String>) {
        let (mut child, stdin, stdout) = match self.launch.start() {
            Ok(started) => started,
            Err(e) => return self.failed(format!("{e:#}")),
        };
        let (exited_tx, exited) = mpsc::channel::<()>();
        let reader = {
            let (generation, tx, waker, alive, watch) =
                (self.generation, self.tx.clone(), self.waker.clone(), self.alive.clone(), self.watch.clone());
            std::thread::Builder::new().name("engine-events".into()).spawn(move || {
                read_events(stdout, generation, &tx, &alive, &waker, &watch);
                drop(exited_tx);
            })
        };
        if let Err(e) = reader {
            reap(&mut child);
            return self.failed(format!("starting the engine reader: {e}"));
        }
        *lock(&self.child) = Some(child);
        // The watchdog kills the engine should it fall silent while it owes an answer; the
        // reader then sees its output end and reports it hung. (Should its thread not start,
        // the engine runs unwatched, as before there was one: nothing to tell the user.)
        {
            let (watch, child) = (self.watch.clone(), self.child.clone());
            let _ = std::thread::Builder::new().name("engine-watchdog".into()).spawn(move || {
                watch.run(|| {
                    if let Some(c) = lock(&child).as_mut() {
                        let _ = c.kill();
                    }
                })
            });
        }
        // Until the link lets go of this process (a newer one took over, or the app is quitting)
        // or the engine stops taking input.
        write_commands(stdin, lines, &self.alive);
        // Its stdin is closed now, so the engine shuts down. Give it a moment, then make sure.
        let _ = exited.recv_timeout(EXIT_GRACE);
        let child = lock(&self.child).take();
        if let Some(mut child) = child {
            reap(&mut child);
        }
        self.watch.finish();
    }
}

/// `prestissimo-engine serve` as a child process: one JSON line per command on its stdin, its stdout lines
/// decoded as events, its stderr appended to a log file. Each process gets a thread that starts
/// it, writes its commands, and reaps it (killing it if it will not exit), plus a reader thread.
pub struct ProcessEngine {
    launch: Arc<Launch>,
    running: Option<Running>,
    /// Events tagged with the generation of the process that sent them; stale ones are dropped.
    tx: Sender<(u64, Event)>,
    rx: Receiver<(u64, Event)>,
    generation: u64,
    waker: Arc<Mutex<Option<Waker>>>,
    volume: Option<f64>,
    /// What each process's watchdog allows (shortened by the tests).
    limits: Limits,
}

impl ProcessEngine {
    /// `prestissimo-engine` next to the running executable, or `PRESTISSIMO_ENGINE` when set; stderr goes to
    /// `%LOCALAPPDATA%\prestissimo\engine.log`.
    pub fn new() -> Result<Self> {
        let program = match std::env::var_os("PRESTISSIMO_ENGINE") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => std::env::current_exe()
                .context("locating the prestissimo executable")?
                .with_file_name(format!("prestissimo-engine{}", std::env::consts::EXE_SUFFIX)),
        };
        Ok(Self::with_command(program, vec!["serve".into()], Some(crate::state::local_dir().join("engine.log"))))
    }

    /// Any program speaking the engine protocol, with these arguments; `log` receives its stderr
    /// (discarded when None).
    pub fn with_command(program: impl Into<PathBuf>, args: Vec<OsString>, log: Option<PathBuf>) -> Self {
        let (tx, rx) = mpsc::channel();
        ProcessEngine {
            launch: Arc::new(Launch { program: program.into(), args, log }),
            running: None,
            tx,
            rx,
            generation: 0,
            waker: Arc::new(Mutex::new(None)),
            volume: None,
            limits: Limits::default(),
        }
    }

    /// Shorter watchdog limits, so tests need not wait 20 s for a hung engine.
    #[cfg(test)]
    fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    pub fn program(&self) -> &Path {
        &self.launch.program
    }

    /// True while a child process is up (or starting) and has not announced its exit.
    pub fn is_running(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.alive.load(Ordering::Acquire))
    }

    /// Queues a line for the engine; false when its thread is gone (the process went away).
    fn write(&mut self, cmd: &Command) -> bool {
        let Some(r) = self.running.as_ref() else { return false };
        let ok = r.input.as_ref().is_some_and(|input| input.send(line(cmd)).is_ok());
        if !ok {
            r.alive.store(false, Ordering::Release);
        }
        ok
    }

    /// Starts a fresh engine process whose first command is `play` (a Play or a Warm). Returns at once: the process is started
    /// on its own thread, and a failure to start it arrives as an `Error` event.
    fn start(&mut self, play: &Command) -> Result<()> {
        // Letting go of the old process closes its input: its thread reaps it (killing it if it
        // lingers), off this thread.
        self.running = None;
        let (input, lines) = mpsc::channel::<String>();
        if let Some(volume) = self.volume {
            let _ = input.send(line(&Command::SetVolume { volume }));
        }
        // The answer is due from now: starting the process is part of answering.
        let watch = Arc::new(Watch::new(self.limits));
        watch.sent(play, Instant::now());
        let _ = input.send(line(play));
        let alive = Arc::new(AtomicBool::new(true));
        let child = Arc::new(Mutex::new(None));
        let (done_tx, done) = mpsc::channel::<()>();
        let process = Process {
            launch: self.launch.clone(),
            generation: self.generation + 1,
            tx: self.tx.clone(),
            waker: self.waker.clone(),
            alive: alive.clone(),
            child: child.clone(),
            watch: watch.clone(),
        };
        std::thread::Builder::new()
            .name("engine-process".into())
            .spawn(move || {
                process.run(lines);
                drop(done_tx);
            })
            .context("starting the engine thread")?;
        self.generation += 1;
        self.running = Some(Running { input: Some(input), alive, child, done, watch });
        Ok(())
    }
}

impl EngineLink for ProcessEngine {
    fn send(&mut self, cmd: Command) -> Result<()> {
        if let Command::SetVolume { volume } = cmd {
            self.volume = Some(volume);
        }
        if self.is_running() {
            // Before the line goes out, so the engine's answer cannot come first.
            if let Some(r) = &self.running {
                r.watch.sent(&cmd, Instant::now());
            }
            if self.write(&cmd) {
                return Ok(());
            }
        }
        match cmd {
            // A stopped engine, or one that exited between our check and the write: a Play
            // starts it, and so does a Warm (getting it ready before the first Play).
            Command::Play { .. } | Command::Warm { .. } => self.start(&cmd),
            // Nothing to pause, seek, warm or stop: the next Play starts from scratch.
            _ => Ok(()),
        }
    }

    fn try_recv(&mut self) -> Option<Event> {
        loop {
            let (generation, ev) = self.rx.try_recv().ok()?;
            if generation == self.generation {
                return Some(ev);
            }
        }
    }

    fn set_waker(&mut self, waker: Waker) -> bool {
        *lock(&self.waker) = Some(waker);
        true
    }

    fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for ProcessEngine {
    fn drop(&mut self) {
        let Some(mut r) = self.running.take() else { return };
        if r.alive.load(Ordering::Acquire) {
            if let Some(input) = &r.input {
                let _ = input.send(line(&Command::Shutdown));
            }
        }
        // The process thread writes what is queued, then closes stdin: the engine sees end of
        // input even if Shutdown was lost. The thread gives it EXIT_GRACE to exit, then kills it;
        // wait for that, so no engine outlives us holding PlayReady and the audio device.
        drop(r.input.take());
        if let Err(RecvTimeoutError::Timeout) = r.done.recv_timeout(EXIT_GRACE + DROP_MARGIN) {
            // The thread is stuck writing to an engine that stopped reading: only a kill frees it.
            if let Some(mut child) = lock(&r.child).take() {
                let _ = child.kill();
            }
        }
    }
}

/// The writer: one line per command, in order, until the sender is dropped or a write fails.
/// Returning drops `stdin`, which closes the engine's input.
fn write_commands(mut stdin: ChildStdin, lines: Receiver<String>, alive: &AtomicBool) {
    for line in lines {
        if stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()).is_err() {
            alive.store(false, Ordering::Release);
            return;
        }
    }
}

fn wake(waker: &Mutex<Option<Waker>>) {
    let w = lock(waker).clone();
    if let Some(w) = w {
        w();
    }
}

/// The reader thread: one event per stdout line until end of file, each also told to the
/// process's watchdog. Lines that are not protocol events are skipped (they are no answer).
/// Ends with an `Exiting` event, synthesised when the engine sent none: [`HUNG`] when the
/// watchdog killed it.
pub(crate) fn read_events<R: Read>(
    out: R,
    generation: u64,
    tx: &Sender<(u64, Event)>,
    alive: &AtomicBool,
    waker: &Mutex<Option<Waker>>,
    watch: &Watch,
) {
    let mut reader = BufReader::with_capacity(16 << 10, out);
    let mut line = Vec::with_capacity(256);
    let mut announced = false;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Ok(text) = std::str::from_utf8(&line) else { continue };
        let Ok(ev) = prestissimo_protocol::decode::<Event>(text) else { continue };
        watch.heard(&ev, Instant::now());
        if matches!(ev, Event::Exiting { .. }) {
            announced = true;
            alive.store(false, Ordering::Release);
        }
        if tx.send((generation, ev)).is_err() {
            watch.finish();
            return;
        }
        wake(waker);
    }
    alive.store(false, Ordering::Release);
    watch.finish();
    if !announced {
        let reason = if watch.hung() { HUNG } else { "engine process ended" };
        let _ = tx.send((generation, Event::Exiting { reason: reason.into() }));
        wake(waker);
    }
}

/// Appends a line to a log file, best effort.
pub fn log_line(path: &Path, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Puts `child` in this process's kill-on-close job: when this process ends, by any means, its
/// last handle to the job closes and Windows ends every process in it at once. Children the
/// engine starts (Media Foundation's protected audio process) join the job with it.
#[cfg(windows)]
pub(crate) fn tie_to_this_process(child: &std::process::Child) {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    // One job for the whole process, never closed by hand: its handle closes when the process ends.
    static JOB: OnceLock<Option<isize>> = OnceLock::new();
    let job = JOB.get_or_init(|| {
        // SAFETY: creating an unnamed job and setting its limits; the handle is kept for good.
        unsafe {
            let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).inspect_err(|e| {
                if std::env::var_os("PRESTISSIMO_JOB_DEBUG").is_some() {
                    eprintln!("creating the job: {e:?}");
                }
            }).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .ok()?;
            Some(job.0 as isize)
        }
    });
    if let Some(job) = job {
        // SAFETY: both handles are valid; a failure only means the engine is not tied (it still
        // stops when its command pipe closes).
        let tied = unsafe { AssignProcessToJobObject(HANDLE(*job as *mut std::ffi::c_void), HANDLE(child.as_raw_handle())) };
        if std::env::var_os("PRESTISSIMO_JOB_DEBUG").is_some() {
            eprintln!("tie engine {} to the job: {tied:?}", child.id());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn counting_waker() -> (Arc<Mutex<Option<Waker>>>, Arc<AtomicUsize>) {
        let n = Arc::new(AtomicUsize::new(0));
        let c = n.clone();
        let w: Waker = Arc::new(move || {
            c.fetch_add(1, Ordering::Relaxed);
        });
        (Arc::new(Mutex::new(Some(w))), n)
    }

    /// A waker that signals a channel, for waiting on a real link's events.
    fn channel_waker(e: &mut ProcessEngine) -> Receiver<()> {
        let (tx, rx) = mpsc::channel::<()>();
        assert!(e.set_waker(Arc::new(move || {
            let _ = tx.send(());
        })));
        rx
    }

    /// Every event up to and including the next `Exiting`, waiting at most `limit`.
    fn until_exiting(e: &mut ProcessEngine, wakes: &Receiver<()>, limit: Duration) -> Vec<Event> {
        let mut got = Vec::new();
        let deadline = Instant::now() + limit;
        while !matches!(got.last(), Some(Event::Exiting { .. })) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(wakes.recv_timeout(left).is_ok(), "no Exiting from the engine; got {got:?}");
            while let Some(ev) = e.try_recv() {
                got.push(ev);
            }
        }
        got
    }

    #[test]
    fn reader_decodes_lines_skips_garbage_and_synthesises_exiting() {
        let input = b"{\"event\":\"ready\",\"startup_ms\":12}\nnot json\n\xff\xfe\n{\"event\":\"loading\",\"catalog_id\":\"1\"}\r\n";
        let (tx, rx) = mpsc::channel();
        let alive = AtomicBool::new(true);
        let (waker, wakes) = counting_waker();
        read_events(&input[..], 3, &tx, &alive, &waker, &Watch::new(Limits::default()));
        let got: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            got,
            vec![
                (3, Event::Ready { startup_ms: 12 }),
                (3, Event::Loading { catalog_id: "1".into() }),
                (3, Event::Exiting { reason: "engine process ended".into() }),
            ]
        );
        assert!(!alive.load(Ordering::Acquire));
        assert_eq!(wakes.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn reader_does_not_duplicate_a_real_exiting_event() {
        let input = b"{\"event\":\"exiting\",\"reason\":\"idle\"}\n";
        let (tx, rx) = mpsc::channel();
        let alive = AtomicBool::new(true);
        let (waker, _) = counting_waker();
        read_events(&input[..], 1, &tx, &alive, &waker, &Watch::new(Limits::default()));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![(1, Event::Exiting { reason: "idle".into() })]);
    }

    #[test]
    fn reader_handles_a_long_session_of_events_within_budget() {
        // Largest plausible input: a four-hour session of position updates at 4 Hz.
        let n = 4 * 60 * 60 * 4;
        let mut input = String::with_capacity(n * 80);
        for i in 0..n {
            input.push_str(&prestissimo_protocol::encode(&Event::Position {
                catalog_id: "1097863108".into(),
                position: i as f64 / 4.0,
                duration: 300.0,
            }));
            input.push('\n');
        }
        let (tx, rx) = mpsc::channel();
        let alive = AtomicBool::new(true);
        let (waker, _) = counting_waker();
        // With its watchdog running, as in a real link: a Position only moves the deadline later,
        // which must not wake the watchdog each time.
        let watch = Arc::new(Watch::new(Limits::default()));
        let killed = Arc::new(AtomicBool::new(false));
        let watchdog = {
            let (watch, killed) = (watch.clone(), killed.clone());
            std::thread::spawn(move || watch.run(|| killed.store(true, Ordering::Release)))
        };
        let t = Instant::now();
        read_events(input.as_bytes(), 1, &tx, &alive, &waker, &watch);
        let took = t.elapsed();
        watchdog.join().unwrap();
        assert_eq!(rx.try_iter().count(), n + 1);
        assert!(took < Duration::from_millis(500), "decoding {n} events took {took:?}");
        assert!(!killed.load(Ordering::Acquire));
        assert!(watch.wakes() <= 3, "{n} positions woke the watchdog {} times", watch.wakes());
    }

    #[test]
    fn a_stopped_engine_only_starts_for_play_and_reports_a_failed_start_as_events() {
        let missing = std::env::temp_dir().join("prestissimo-test-no-such-engine.exe");
        let mut e = ProcessEngine::with_command(&missing, vec!["serve".into()], None);
        let wakes = channel_waker(&mut e);
        // None of these may try to start the (missing) engine.
        e.send(Command::SetVolume { volume: 0.4 }).unwrap();
        e.send(Command::Pause).unwrap();
        e.send(Command::Prefetch { catalog_ids: vec!["1".into()] }).unwrap();
        e.send(Command::Shutdown).unwrap();
        assert!(!e.is_running());
        assert_eq!(e.generation(), 0);
        assert_eq!(e.volume, Some(0.4));
        // Play returns at once; the failure to start arrives as events.
        let t = Instant::now();
        e.send(Command::Play { catalog_id: "1".into(), position: None }).unwrap();
        let queued = t.elapsed();
        assert_eq!(e.generation(), 1);
        let got = until_exiting(&mut e, &wakes, Duration::from_secs(10));
        match &got[..] {
            [Event::Error { catalog_id: None, message, fatal: true }, Event::Exiting { .. }] => {
                assert!(message.contains("starting the engine"), "{message}")
            }
            other => panic!("unexpected events {other:?}"),
        }
        assert!(!e.is_running());
        assert!(queued < Duration::from_millis(5), "Play on a stopped engine took {queued:?} on the calling thread");
    }

    /// A real child process: `cmd /C type file` prints canned events and exits, like an engine
    /// that plays a song to its end and then idles out. The next Play must start a new one.
    #[cfg(windows)]
    #[test]
    fn process_engine_reads_a_child_and_respawns_it_after_exit() {
        let dir = std::env::temp_dir().join(format!("prestissimo-engine-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("events.jsonl");
        std::fs::write(
            &script,
            "{\"event\":\"ready\",\"startup_ms\":5}\n{\"event\":\"ended\",\"catalog_id\":\"7\"}\n",
        )
        .unwrap();
        let log = dir.join("engine.log");
        let mut e = ProcessEngine::with_command(
            "cmd",
            vec!["/C".into(), "type".into(), script.clone().into_os_string()],
            Some(log.clone()),
        );
        let wakes = channel_waker(&mut e);
        e.send(Command::SetVolume { volume: 0.3 }).unwrap();

        for round in 0..2 {
            // The UI thread only queues the Play: process start and log rotation are elsewhere.
            let t = Instant::now();
            e.send(Command::Play { catalog_id: "7".into(), position: None }).unwrap();
            let queued = t.elapsed();
            let got = until_exiting(&mut e, &wakes, Duration::from_secs(10));
            let first_events = t.elapsed();
            eprintln!("round {round}: Play queued in {queued:?}, a real child started and ran to its end in {first_events:?}");
            assert!(queued < Duration::from_millis(5), "Play took {queued:?} on the calling thread");
            assert_eq!(
                got,
                vec![
                    Event::Ready { startup_ms: 5 },
                    Event::Ended { catalog_id: "7".into() },
                    Event::Exiting { reason: "engine process ended".into() },
                ],
                "round {round}"
            );
            assert!(!e.is_running());
            // Commands to the exited engine are dropped quietly.
            e.send(Command::Pause).unwrap();
        }
        assert_eq!(e.generation(), 2, "the second Play started a second process");
        drop(e);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An engine that never reads its input and never exits (`ping` standing in for a hung
    /// engine) is killed when the link is dropped, within the grace period.
    #[cfg(windows)]
    #[test]
    fn dropping_the_link_kills_an_engine_that_will_not_exit() {
        let mut e = ProcessEngine::with_command("ping", vec!["-n".into(), "60".into(), "127.0.0.1".into()], None);
        e.send(Command::Play { catalog_id: "1".into(), position: None }).unwrap();
        let slot = e.running.as_ref().unwrap().child.clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Some(c) = lock(&slot).as_ref() {
                break c.id();
            }
            assert!(Instant::now() < deadline, "the child never started");
            std::thread::sleep(Duration::from_millis(5));
        };
        let t = Instant::now();
        drop(e);
        let took = t.elapsed();
        assert!(took < EXIT_GRACE + DROP_MARGIN + Duration::from_millis(250), "drop took {took:?}");
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist runs");
        let listed = String::from_utf8_lossy(&out.stdout);
        assert!(!listed.contains(&format!("\"{pid}\"")), "the engine {pid} is still running: {listed}");
    }

    // ---- the hung-engine watchdog ----

    fn play(id: &str) -> Command {
        Command::Play { catalog_id: id.into(), position: None }
    }

    fn position(at: f64) -> Event {
        Event::Position { catalog_id: "7".into(), position: at, duration: 200.0 }
    }

    #[test]
    fn the_watchdog_kills_only_past_a_deadline_and_never_wakes_while_nothing_is_due() {
        // The song's own start and the exit are tested elsewhere: long limits here.
        let limits = Limits { play: Duration::from_secs(60), exit: Duration::from_secs(60), ..Limits::all(Duration::from_millis(200)) };
        let watch = Arc::new(Watch::new(limits));
        let killed = Arc::new(Mutex::new(None::<Instant>));
        let dog = {
            let (watch, killed) = (watch.clone(), killed.clone());
            std::thread::spawn(move || watch.run(|| *lock(&killed) = Some(Instant::now())))
        };
        // Idle: nothing due, so not a single wake-up.
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(watch.wakes(), 0, "the watchdog woke with nothing due");

        // A Play answered in time, then a song reporting its positions in time: no kill, and
        // the watchdog wakes about once per limit, not once per Position.
        watch.sent(&play("7"), Instant::now());
        std::thread::sleep(Duration::from_millis(50));
        watch.heard(&Event::Loading { catalog_id: "7".into() }, Instant::now());
        watch.heard(&Event::Playing { catalog_id: "7".into(), position: 0.0, duration: 200.0, first_audio_ms: None }, Instant::now());
        let before = watch.wakes();
        for i in 0..40 {
            std::thread::sleep(Duration::from_millis(25));
            watch.heard(&position(i as f64 / 40.0), Instant::now());
            // Prefetch answers in between change nothing.
            watch.heard(&Event::Prefetched { catalog_id: "8".into() }, Instant::now());
        }
        let woke = watch.wakes() - before;
        assert!(woke <= 20, "40 positions woke the watchdog {woke} times");
        assert!(lock(&killed).is_none(), "a song reporting in time was taken for hung");

        // Paused: nothing due again; after settling, the watchdog does not wake at all.
        watch.sent(&Command::Pause, Instant::now());
        watch.heard(&Event::Paused { catalog_id: "7".into(), position: 1.0 }, Instant::now());
        std::thread::sleep(Duration::from_millis(50));
        let settled = watch.wakes();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(watch.wakes(), settled, "the watchdog woke while the engine idled");
        assert!(lock(&killed).is_none());

        // A Play nobody answers: killed once the answer is overdue, not before.
        let asked = Instant::now();
        watch.sent(&play("8"), asked);
        // A second Play does not push the answer back (the song's start, for the latest Play,
        // is its own deadline).
        std::thread::sleep(Duration::from_millis(100));
        let again = Instant::now();
        watch.sent(&play("9"), again);
        assert_eq!(watch.deadlines(), (Some(asked + limits.answer), Some(again + limits.play)));
        dog.join().unwrap();
        let at = lock(&killed).expect("the silent engine was killed");
        assert!(at >= asked + limits.answer, "killed {:?} after the Play", at - asked);
        assert!(at < asked + limits.answer + Duration::from_millis(250), "killed only {:?} after the Play", at - asked);
        assert!(watch.hung());
    }

    #[test]
    fn a_position_overdue_while_playing_kills_but_stop_and_pause_expect_none() {
        let limits = Limits { position: Duration::from_millis(150), ..Limits::all(Duration::from_secs(60)) };
        for (stopped_by, killed_expected) in [(None, true), (Some(Command::Stop), false), (Some(Command::Pause), false)] {
            let watch = Arc::new(Watch::new(limits));
            let killed = Arc::new(AtomicBool::new(false));
            let dog = {
                let (watch, killed) = (watch.clone(), killed.clone());
                std::thread::spawn(move || watch.run(|| killed.store(true, Ordering::Release)))
            };
            watch.heard(&Event::Playing { catalog_id: "7".into(), position: 0.0, duration: 200.0, first_audio_ms: None }, Instant::now());
            if let Some(cmd) = &stopped_by {
                watch.sent(cmd, Instant::now());
            }
            std::thread::sleep(Duration::from_millis(450));
            assert_eq!(killed.load(Ordering::Acquire), killed_expected, "after {stopped_by:?}");
            watch.finish();
            dog.join().unwrap();
        }
    }

    #[test]
    fn a_plays_song_is_due_from_the_engines_first_word_until_it_starts_fails_or_finds_no_speakers() {
        let ms = Duration::from_millis;
        let limits = Limits { answer: ms(100), start: ms(1000), play: ms(300), position: ms(10_000), exit: ms(500) };
        let watch = Watch::new(limits);
        let t0 = Instant::now();
        let at = |n: u64| t0 + ms(n);
        // A Play that starts the engine: its first word is due after the start-up, and the song
        // no sooner than the start-up plus its own limit.
        watch.sent(&play("7"), t0);
        assert_eq!(watch.deadlines(), (Some(at(1000)), Some(at(1300))));
        // Ready: the song's limit runs from now. Loading (said at once) changes nothing, nor do
        // reports about another song still in flight.
        watch.heard(&Event::Ready { startup_ms: 900 }, at(900));
        assert_eq!(watch.deadlines(), (None, Some(at(1200))));
        watch.heard(&Event::Loading { catalog_id: "7".into() }, at(901));
        watch.heard(&Event::Position { catalog_id: "6".into(), position: 1.0, duration: 200.0 }, at(902));
        watch.heard(&Event::Error { catalog_id: Some("5".into()), message: "seek: busy".into(), fatal: false }, at(903));
        watch.heard(&Event::Prefetched { catalog_id: "8".into() }, at(904));
        assert_eq!(watch.deadlines(), (None, Some(at(1200))), "only the asked song's start answers the Play");
        // It starts.
        watch.heard(&Event::Playing { catalog_id: "7".into(), position: 0.0, duration: 200.0, first_audio_ms: None }, at(1000));
        assert_eq!(watch.deadlines(), (None, None));

        // To a running engine: an answer is due soon, the song a play limit on; each of these ends
        // the wait for the song.
        for (answer, what) in [
            (Event::Playing { catalog_id: "8".into(), position: 0.0, duration: 200.0, first_audio_ms: None }, "it plays"),
            (Event::Position { catalog_id: "8".into(), position: 0.5, duration: 200.0 }, "it kept playing"),
            (Event::Paused { catalog_id: "8".into(), position: 0.0 }, "it is paused"),
            (Event::Ended { catalog_id: "8".into() }, "it ended"),
            (Event::Error { catalog_id: Some("8".into()), message: "license HTTP 500".into(), fatal: false }, "it failed"),
            (Event::Error { catalog_id: None, message: "no sign-in".into(), fatal: true }, "nothing can play"),
            (Event::NoOutputDevice, "it waits for speakers, however long"),
            (Event::Exiting { reason: "shutdown".into() }, "the engine is leaving"),
        ] {
            watch.sent(&play("8"), at(2000));
            assert_eq!(watch.deadlines(), (Some(at(2100)), Some(at(2300))));
            watch.heard(&Event::Loading { catalog_id: "8".into() }, at(2001));
            assert_eq!(watch.deadlines(), (None, Some(at(2300))), "Loading is no start ({what})");
            watch.heard(&answer, at(2002));
            assert_eq!(watch.deadlines().1, None, "{what}");
        }
        // The user stops the load (or the app quits): nothing is due any more.
        for cmd in [Command::Stop, Command::Shutdown] {
            watch.sent(&play("9"), at(3000));
            watch.heard(&Event::Loading { catalog_id: "9".into() }, at(3001));
            watch.sent(&cmd, at(3002));
            assert_eq!(watch.deadlines(), (None, None), "{cmd:?}");
        }
        // A Warm to an engine that has spoken owes nothing (a warm-up can end without a word);
        // one that starts the engine owes its first word.
        watch.sent(&Command::Warm { catalog_id: "9".into() }, at(4000));
        assert_eq!(watch.deadlines(), (None, None));
        let fresh = Watch::new(limits);
        fresh.sent(&Command::Warm { catalog_id: "9".into() }, t0);
        assert_eq!(fresh.deadlines(), (Some(at(1000)), None));
    }

    #[test]
    fn an_engine_that_announced_its_exit_is_killed_only_if_it_does_not_end() {
        let limits = Limits { exit: Duration::from_millis(200), ..Limits::all(Duration::from_secs(60)) };
        for ends in [true, false] {
            let watch = Arc::new(Watch::new(limits));
            let killed = Arc::new(Mutex::new(None::<Instant>));
            let dog = {
                let (watch, killed) = (watch.clone(), killed.clone());
                std::thread::spawn(move || watch.run(|| *lock(&killed) = Some(Instant::now())))
            };
            let said = Instant::now();
            watch.heard(&Event::Exiting { reason: "idle for 600 s".into() }, said);
            if ends {
                // Its output closes in time: the reader finishes the watch.
                std::thread::sleep(Duration::from_millis(50));
                watch.finish();
                dog.join().unwrap();
                assert!(lock(&killed).is_none(), "an engine that ended was killed");
                assert!(!watch.hung());
            } else {
                dog.join().unwrap();
                let at = lock(&killed).expect("an engine lingering after its Exiting is killed");
                assert!(at >= said + limits.exit && at < said + limits.exit + Duration::from_millis(250), "{:?}", at - said);
                assert!(watch.hung());
            }
        }
    }

    /// This test binary, run again as a stand-in engine in `mode` (see [`stand_in_engine`]),
    /// behind a link whose watchdog allows `limits`.
    fn stand_in(mode: &str, limits: Limits) -> ProcessEngine {
        let exe = std::env::current_exe().expect("the test binary");
        let args: Vec<OsString> = vec![
            "--exact".into(),
            "engine::tests::stand_in_engine".into(),
            "--nocapture".into(),
            "-q".into(),
            format!("stand-in={mode}").into(),
        ];
        ProcessEngine::with_command(exe, args, None).with_limits(limits)
    }

    /// Every event until one `stop` matches (included), waiting at most `limit`, with the time
    /// each was taken.
    fn events_until(
        e: &mut ProcessEngine,
        wakes: &Receiver<()>,
        limit: Duration,
        stop: impl Fn(&Event) -> bool,
    ) -> Vec<(Event, Instant)> {
        let mut got: Vec<(Event, Instant)> = Vec::new();
        let deadline = Instant::now() + limit;
        while !got.last().is_some_and(|(ev, _)| stop(ev)) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(wakes.recv_timeout(left).is_ok(), "nothing more from the engine; got {got:?}");
            while let Some(ev) = e.try_recv() {
                got.push((ev, Instant::now()));
            }
        }
        got
    }

    fn child_pid(e: &ProcessEngine) -> u32 {
        let slot = e.running.as_ref().unwrap().child.clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(c) = lock(&slot).as_ref() {
                return c.id();
            }
            assert!(Instant::now() < deadline, "the child never started");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(windows)]
    /// Whether process `pid` ends within `limit` (a kill or an exit is carried out on another thread).
    fn ended_within(pid: u32, limit: Duration) -> bool {
        let t = Instant::now();
        loop {
            if !still_running(pid) {
                return true;
            }
            if t.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn still_running(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist runs");
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    /// Not a test of its own: the stand-in engine the watchdog tests start. Without a
    /// `stand-in=<mode>` argument (every normal run) it returns at once.
    #[test]
    fn stand_in_engine() {
        let Some(mode) = std::env::args().find_map(|a| a.strip_prefix("stand-in=").map(str::to_owned)) else {
            return;
        };
        let say = |ev: Event| {
            let mut out = std::io::stdout().lock();
            // A line of its own, whatever the test harness printed before it.
            let _ = writeln!(out, "\n{}", prestissimo_protocol::encode(&ev));
            let _ = out.flush();
        };
        let (tx, commands) = mpsc::channel::<Command>();
        std::thread::spawn(move || {
            for l in std::io::stdin().lock().lines() {
                let Ok(l) = l else { break };
                if let Ok(c) = prestissimo_protocol::decode::<Command>(&l) {
                    if tx.send(c).is_err() {
                        break;
                    }
                }
            }
        });
        let playing = |id: &str| Event::Playing { catalog_id: id.into(), position: 0.0, duration: 200.0, first_audio_ms: Some(5) };
        match mode.as_str() {
            // Takes its commands and never says a word, until its input closes.
            "silent" => for _ in commands {},
            // Plays the first song asked for, reports three positions, then falls silent while
            // staying alive.
            "hangs-playing" => {
                for c in &commands {
                    if let Command::Play { catalog_id, .. } = c {
                        say(Event::Ready { startup_ms: 1 });
                        say(Event::Loading { catalog_id: catalog_id.clone() });
                        say(playing(&catalog_id));
                        for i in 1..=3 {
                            std::thread::sleep(Duration::from_millis(20));
                            say(Event::Position { catalog_id: catalog_id.clone(), position: i as f64 * 0.25, duration: 200.0 });
                        }
                        break;
                    }
                }
                for _ in commands {}
            }
            // Starts on the first Play, says Loading, then falls silent while staying alive: a
            // preparation that hangs.
            "hangs-loading" => {
                if let Ok(Command::Play { catalog_id, .. }) = commands.recv() {
                    say(Event::Ready { startup_ms: 1 });
                    say(Event::Loading { catalog_id });
                }
                for _ in commands {}
            }
            // Starts on the first Play, says Loading and that there are no speakers, then waits
            // for them, silently, for as long as it takes.
            "waits-for-speakers" => {
                if let Ok(Command::Play { catalog_id, .. }) = commands.recv() {
                    say(Event::Ready { startup_ms: 1 });
                    say(Event::Loading { catalog_id });
                    say(Event::NoOutputDevice);
                }
                for _ in commands {}
            }
            // Says Ready and that it exits idle on its first command, then never ends (its
            // teardown hangs), output open, until its input closes.
            "lingers-after-exiting" => {
                if commands.recv().is_ok() {
                    say(Event::Ready { startup_ms: 1 });
                    say(Event::Exiting { reason: "idle for 1 s".into() });
                }
                for _ in commands {}
            }
            // Answers like a healthy engine: Ready at once (after 700 ms of start-up for
            // "slow-start"), Warmed for a Warm, Loading and Playing for a Play and then a
            // Position every 25 ms until a Pause (answered with Paused) or a Stop.
            "healthy" | "slow-start" => {
                if mode == "slow-start" {
                    std::thread::sleep(Duration::from_millis(700));
                }
                say(Event::Ready { startup_ms: 1 });
                let mut current: Option<String> = None;
                let mut at = 0.0;
                loop {
                    let next = if current.is_some() {
                        match commands.recv_timeout(Duration::from_millis(25)) {
                            Ok(c) => Some(c),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match commands.recv() {
                            Ok(c) => Some(c),
                            Err(_) => break,
                        }
                    };
                    match next {
                        None => {
                            at += 0.025;
                            let id = current.clone().unwrap_or_default();
                            say(Event::Position { catalog_id: id, position: at, duration: 200.0 });
                        }
                        Some(Command::Warm { catalog_id }) => say(Event::Warmed { catalog_id, ms: 1 }),
                        Some(Command::Play { catalog_id, .. }) => {
                            say(Event::Loading { catalog_id: catalog_id.clone() });
                            say(playing(&catalog_id));
                            current = Some(catalog_id);
                        }
                        Some(Command::Pause) => {
                            if let Some(id) = current.take() {
                                say(Event::Paused { catalog_id: id, position: at });
                            }
                        }
                        Some(Command::Stop) => current = None,
                        Some(Command::Shutdown) => {
                            say(Event::Exiting { reason: "shutdown".into() });
                            break;
                        }
                        Some(_) => {}
                    }
                }
            }
            other => panic!("unknown stand-in mode {other}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_silent_engine_that_owes_an_answer_is_killed_and_reported_hung() {
        // An engine that never says a word owes its first one by the start-up limit.
        let answer = Duration::from_millis(400);
        let mut e = stand_in("silent", Limits { start: answer, ..Limits::all(Duration::from_secs(60)) });
        let wakes = channel_waker(&mut e);
        for round in 1..=2u64 {
            let t = Instant::now();
            e.send(play("7")).unwrap();
            let pid = child_pid(&e);
            let got = events_until(&mut e, &wakes, Duration::from_secs(20), |ev| matches!(ev, Event::Exiting { .. }));
            let took = t.elapsed();
            let got: Vec<Event> = got.into_iter().map(|(ev, _)| ev).collect();
            assert_eq!(got, vec![Event::Exiting { reason: HUNG.into() }], "round {round}");
            assert!(took >= answer, "round {round}: killed after {took:?}, before the answer was due");
            assert!(took < answer + Duration::from_secs(3), "round {round}: killed only after {took:?}");
            assert!(!e.is_running());
            assert!(ended_within(pid, Duration::from_secs(5)), "round {round}: the hung engine {pid} is still running");
            // The next Play starts a fresh engine (the app's restart).
            assert_eq!(e.generation(), round);
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_engine_that_stops_reporting_positions_while_playing_is_killed() {
        // Generous other limits: the stand-in's own start-up must not count as a hang here.
        let position = Duration::from_millis(500);
        let mut e = stand_in("hangs-playing", Limits { position, ..Limits::all(Duration::from_secs(10)) });
        let wakes = channel_waker(&mut e);
        e.send(play("7")).unwrap();
        let got = events_until(&mut e, &wakes, Duration::from_secs(30), |ev| matches!(ev, Event::Exiting { .. }));
        let events: Vec<&Event> = got.iter().map(|(ev, _)| ev).collect();
        assert_eq!(
            events,
            vec![
                &Event::Ready { startup_ms: 1 },
                &Event::Loading { catalog_id: "7".into() },
                &Event::Playing { catalog_id: "7".into(), position: 0.0, duration: 200.0, first_audio_ms: Some(5) },
                &Event::Position { catalog_id: "7".into(), position: 0.25, duration: 200.0 },
                &Event::Position { catalog_id: "7".into(), position: 0.5, duration: 200.0 },
                &Event::Position { catalog_id: "7".into(), position: 0.75, duration: 200.0 },
                &Event::Exiting { reason: HUNG.into() },
            ]
        );
        let last_position = got[5].1;
        let silence = got[6].1 - last_position;
        // The reader saw the last Position a little before this test took it.
        assert!(silence + Duration::from_millis(100) >= position, "killed {silence:?} after the last position");
        assert!(silence < position + Duration::from_secs(2), "killed only {silence:?} after the last position");
        assert!(!e.is_running());
    }

    #[cfg(windows)]
    #[test]
    fn an_idle_engine_is_never_killed_and_no_thread_wakes_for_it() {
        let position = Duration::from_millis(300);
        let mut e = stand_in("healthy", Limits { position, ..Limits::all(Duration::from_secs(10)) });
        let wakes = channel_waker(&mut e);
        e.send(Command::Warm { catalog_id: "7".into() }).unwrap();
        let got = events_until(&mut e, &wakes, Duration::from_secs(30), |ev| matches!(ev, Event::Warmed { .. }));
        let got: Vec<Event> = got.into_iter().map(|(ev, _)| ev).collect();
        assert_eq!(got, vec![Event::Ready { startup_ms: 1 }, Event::Warmed { catalog_id: "7".into(), ms: 1 }]);
        let watch = e.running.as_ref().unwrap().watch.clone();

        // Warm and idle, for five times the limit: not killed, no event, and neither the
        // watchdog nor the link's waker wakes once.
        let idle = |e: &mut ProcessEngine, what: &str| {
            // The watchdog settles first (its count stops moving: on a busy PC the wake that
            // clears the last answer due can come late), and wake-ups for events already taken
            // are let go.
            let mut before = watch.wakes();
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(100));
                let now = watch.wakes();
                if now == before {
                    break;
                }
                before = now;
            }
            while wakes.try_recv().is_ok() {}
            let before = watch.wakes();
            std::thread::sleep(position * 5);
            assert_eq!(watch.wakes(), before, "the watchdog woke while the engine idled ({what})");
            assert!(wakes.try_recv().is_err(), "the link woke the app while the engine idled ({what})");
            assert!(e.try_recv().is_none());
            assert!(e.is_running(), "an idle engine was killed ({what})");
        };
        idle(&mut e, "warm");

        // Playing, a Position every 25 ms: never killed, and the watchdog wakes about once per
        // limit, not once per Position.
        let before = watch.wakes();
        e.send(play("7")).unwrap();
        let t = Instant::now();
        let mut positions = 0u64;
        while t.elapsed() < position * 5 {
            if wakes.recv_timeout(Duration::from_millis(50)).is_ok() {
                while let Some(ev) = e.try_recv() {
                    assert!(!matches!(ev, Event::Exiting { .. }), "a healthy engine was killed");
                    positions += matches!(ev, Event::Position { .. }) as u64;
                }
            }
        }
        let woke = watch.wakes() - before;
        assert!(positions >= 20, "only {positions} positions");
        assert!(woke < positions / 2, "the watchdog woke {woke} times for {positions} positions");

        // Paused: idle again.
        e.send(Command::Pause).unwrap();
        let got = events_until(&mut e, &wakes, Duration::from_secs(10), |ev| matches!(ev, Event::Paused { .. }));
        assert!(got.iter().all(|(ev, _)| !matches!(ev, Event::Exiting { .. })));
        idle(&mut e, "paused");

        // A clean shutdown still works.
        let pid = child_pid(&e);
        drop(e);
        assert!(ended_within(pid, Duration::from_secs(5)), "the stand-in {pid} outlived the link");
    }

    #[cfg(windows)]
    #[test]
    fn a_play_whose_song_never_starts_is_killed_but_one_waiting_for_speakers_is_not() {
        // Loading, then nothing: the preparation hung. Killed a play limit after the engine's
        // first word, though it answered the Play at once.
        let play_limit = Duration::from_millis(500);
        let mut e = stand_in("hangs-loading", Limits { play: play_limit, ..Limits::all(Duration::from_secs(30)) });
        let wakes = channel_waker(&mut e);
        e.send(play("7")).unwrap();
        let pid = child_pid(&e);
        let got = events_until(&mut e, &wakes, Duration::from_secs(30), |ev| matches!(ev, Event::Exiting { .. }));
        let events: Vec<&Event> = got.iter().map(|(ev, _)| ev).collect();
        assert_eq!(
            events,
            vec![&Event::Ready { startup_ms: 1 }, &Event::Loading { catalog_id: "7".into() }, &Event::Exiting { reason: HUNG.into() }]
        );
        let silence = got[2].1 - got[1].1;
        assert!(silence + Duration::from_millis(100) >= play_limit, "killed {silence:?} after Loading");
        assert!(silence < play_limit + Duration::from_secs(2), "killed only {silence:?} after Loading");
        assert!(ended_within(pid, Duration::from_secs(5)), "the hung engine {pid} is still running");

        // No speakers: it may wait as long as it takes, and nothing wakes meanwhile.
        let play_limit = Duration::from_millis(300);
        let mut e = stand_in("waits-for-speakers", Limits { play: play_limit, ..Limits::all(Duration::from_secs(30)) });
        let wakes = channel_waker(&mut e);
        e.send(play("7")).unwrap();
        let got = events_until(&mut e, &wakes, Duration::from_secs(30), |ev| matches!(ev, Event::NoOutputDevice));
        assert_eq!(got.len(), 3, "{got:?}");
        let watch = e.running.as_ref().unwrap().watch.clone();
        std::thread::sleep(Duration::from_millis(100));
        while wakes.try_recv().is_ok() {}
        let before = watch.wakes();
        std::thread::sleep(play_limit * 5);
        assert!(e.try_recv().is_none(), "an engine waiting for speakers was taken for hung");
        assert!(e.is_running());
        assert_eq!(watch.wakes(), before, "the watchdog woke while the engine waited for speakers");
        let pid = child_pid(&e);
        drop(e);
        assert!(ended_within(pid, Duration::from_secs(5)));
    }

    #[cfg(windows)]
    #[test]
    fn a_slow_start_is_not_taken_for_a_hang() {
        // Its first word comes 700 ms after it starts (plus the test binary's own start), far past
        // the answer limit but within the start-up limit.
        let mut e = stand_in(
            "slow-start",
            Limits { answer: Duration::from_millis(200), position: Duration::from_secs(5), ..Limits::all(Duration::from_secs(20)) },
        );
        let wakes = channel_waker(&mut e);
        let t = Instant::now();
        e.send(play("7")).unwrap();
        let got = events_until(&mut e, &wakes, Duration::from_secs(30), |ev| matches!(ev, Event::Playing { .. } | Event::Exiting { .. }));
        let events: Vec<Event> = got.into_iter().map(|(ev, _)| ev).collect();
        assert_eq!(
            events,
            vec![
                Event::Ready { startup_ms: 1 },
                Event::Loading { catalog_id: "7".into() },
                Event::Playing { catalog_id: "7".into(), position: 0.0, duration: 200.0, first_audio_ms: Some(5) },
            ]
        );
        assert!(t.elapsed() >= Duration::from_millis(700));
        assert!(e.is_running());
        e.send(Command::Pause).unwrap();
        let got = events_until(&mut e, &wakes, Duration::from_secs(10), |ev| matches!(ev, Event::Paused { .. } | Event::Exiting { .. }));
        assert!(matches!(got.last(), Some((Event::Paused { .. }, _))), "{got:?}");
    }

    #[cfg(windows)]
    #[test]
    fn an_engine_that_lingers_after_its_exiting_is_killed() {
        // It said Exiting, then its teardown hung with its output open: killed an exit limit
        // later, and the app hears no second Exiting.
        let exit = Duration::from_millis(400);
        let mut e = stand_in("lingers-after-exiting", Limits { exit, ..Limits::all(Duration::from_secs(30)) });
        let wakes = channel_waker(&mut e);
        e.send(Command::Warm { catalog_id: "7".into() }).unwrap();
        let pid = child_pid(&e);
        let got = events_until(&mut e, &wakes, Duration::from_secs(30), |ev| matches!(ev, Event::Exiting { .. }));
        let said = got.last().unwrap().1;
        let events: Vec<Event> = got.into_iter().map(|(ev, _)| ev).collect();
        assert_eq!(events, vec![Event::Ready { startup_ms: 1 }, Event::Exiting { reason: "idle for 1 s".into() }]);
        assert!(!e.is_running(), "an engine that announced its exit is not running for the app");
        let watch = e.running.as_ref().unwrap().watch.clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !watch.hung() {
            assert!(Instant::now() < deadline, "the lingering engine was never killed");
            std::thread::sleep(Duration::from_millis(10));
        }
        let killed = said.elapsed();
        assert!(killed + Duration::from_millis(100) >= exit, "killed {killed:?} after its Exiting");
        assert!(killed < exit + Duration::from_secs(2), "killed only {killed:?} after its Exiting");
        let gone = Instant::now() + Duration::from_secs(5);
        while still_running(pid) {
            assert!(Instant::now() < gone, "the lingering engine {pid} is still running");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(e.try_recv().is_none(), "a second Exiting reached the app");
    }
}
