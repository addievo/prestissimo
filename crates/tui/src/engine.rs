//! The link to the playback engine: [`EngineLink`], the real [`ProcessEngine`] that drives the
//! `am-engine serve` child process, and [`RecordingEngine`] for tests.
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

use am_protocol::{Command, Event};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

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

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One protocol line, newline included.
fn line(cmd: &Command) -> String {
    let mut line = am_protocol::encode(cmd);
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
}

/// The thread that owns one engine process from start to reaping.
struct Process {
    launch: Arc<Launch>,
    generation: u64,
    tx: Sender<(u64, Event)>,
    waker: Arc<Mutex<Option<Waker>>>,
    alive: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Process {
    fn emit(&self, ev: Event) {
        if self.tx.send((self.generation, ev)).is_ok() {
            wake(&self.waker);
        }
    }

    /// Reports a process that never got going, in the app's terms: the song it asked for cannot
    /// play (an error about the current song), and there is no engine.
    fn failed(&self, message: String) {
        self.alive.store(false, Ordering::Release);
        self.emit(Event::Error { catalog_id: None, message });
        self.emit(Event::Exiting { reason: "the engine did not start".into() });
    }

    fn run(self, lines: Receiver<String>) {
        let (mut child, stdin, stdout) = match self.launch.start() {
            Ok(started) => started,
            Err(e) => return self.failed(format!("{e:#}")),
        };
        let (exited_tx, exited) = mpsc::channel::<()>();
        let reader = {
            let (generation, tx, waker, alive) = (self.generation, self.tx.clone(), self.waker.clone(), self.alive.clone());
            std::thread::Builder::new().name("engine-events".into()).spawn(move || {
                read_events(stdout, generation, &tx, &alive, &waker);
                drop(exited_tx);
            })
        };
        if let Err(e) = reader {
            reap(&mut child);
            return self.failed(format!("starting the engine reader: {e}"));
        }
        *lock(&self.child) = Some(child);
        // Until the link lets go of this process (a newer one took over, or the app is quitting)
        // or the engine stops taking input.
        write_commands(stdin, lines, &self.alive);
        // Its stdin is closed now, so the engine shuts down. Give it a moment, then make sure.
        let _ = exited.recv_timeout(EXIT_GRACE);
        let child = lock(&self.child).take();
        if let Some(mut child) = child {
            reap(&mut child);
        }
    }
}

/// `am-engine serve` as a child process: one JSON line per command on its stdin, its stdout lines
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
}

impl ProcessEngine {
    /// `am-engine` next to the running executable, or `AM_ENGINE` when set; stderr goes to
    /// `%LOCALAPPDATA%\amtui\engine.log`.
    pub fn new() -> Result<Self> {
        let program = match std::env::var_os("AM_ENGINE") {
            Some(p) if !p.is_empty() => PathBuf::from(p),
            _ => std::env::current_exe()
                .context("locating the am executable")?
                .with_file_name(format!("am-engine{}", std::env::consts::EXE_SUFFIX)),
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
        }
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
        };
        std::thread::Builder::new()
            .name("engine-process".into())
            .spawn(move || {
                process.run(lines);
                drop(done_tx);
            })
            .context("starting the engine thread")?;
        self.generation += 1;
        self.running = Some(Running { input: Some(input), alive, child, done });
        Ok(())
    }
}

impl EngineLink for ProcessEngine {
    fn send(&mut self, cmd: Command) -> Result<()> {
        if let Command::SetVolume { volume } = cmd {
            self.volume = Some(volume);
        }
        if self.is_running() && self.write(&cmd) {
            return Ok(());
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

/// The reader thread: one event per stdout line until end of file. Lines that are not protocol
/// events are skipped. Ends with an `Exiting` event, synthesised when the engine sent none.
pub(crate) fn read_events<R: Read>(
    out: R,
    generation: u64,
    tx: &Sender<(u64, Event)>,
    alive: &AtomicBool,
    waker: &Mutex<Option<Waker>>,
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
        let Ok(ev) = am_protocol::decode::<Event>(text) else { continue };
        if matches!(ev, Event::Exiting { .. }) {
            announced = true;
            alive.store(false, Ordering::Release);
        }
        if tx.send((generation, ev)).is_err() {
            return;
        }
        wake(waker);
    }
    alive.store(false, Ordering::Release);
    if !announced {
        let _ = tx.send((generation, Event::Exiting { reason: "engine process ended".into() }));
        wake(waker);
    }
}

/// Appends a line to a log file, best effort.
pub fn log_line(path: &Path, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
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
        read_events(&input[..], 3, &tx, &alive, &waker);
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
        read_events(&input[..], 1, &tx, &alive, &waker);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![(1, Event::Exiting { reason: "idle".into() })]);
    }

    #[test]
    fn reader_handles_a_long_session_of_events_within_budget() {
        // Largest plausible input: a four-hour session of position updates at 4 Hz.
        let n = 4 * 60 * 60 * 4;
        let mut input = String::with_capacity(n * 80);
        for i in 0..n {
            input.push_str(&am_protocol::encode(&Event::Position {
                catalog_id: "1097863108".into(),
                position: i as f64 / 4.0,
                duration: 300.0,
            }));
            input.push('\n');
        }
        let (tx, rx) = mpsc::channel();
        let alive = AtomicBool::new(true);
        let (waker, _) = counting_waker();
        let t = Instant::now();
        read_events(input.as_bytes(), 1, &tx, &alive, &waker);
        let took = t.elapsed();
        assert_eq!(rx.try_iter().count(), n + 1);
        assert!(took < Duration::from_millis(500), "decoding {n} events took {took:?}");
    }

    #[test]
    fn a_stopped_engine_only_starts_for_play_and_reports_a_failed_start_as_events() {
        let missing = std::env::temp_dir().join("amtui-test-no-such-engine.exe");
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
            [Event::Error { catalog_id: None, message }, Event::Exiting { .. }] => {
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
        let dir = std::env::temp_dir().join(format!("amtui-engine-test-{}", std::process::id()));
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
}
