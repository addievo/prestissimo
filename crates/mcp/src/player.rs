//! The player end: one JSON line per [`ControlRequest`] over the control pipe of the running
//! player (the `prestissimo` TUI, or `prestissimo --headless`), one [`ControlResponse`] line back.
//!
//! The connection is opened on the first request and kept. When no player is running, one is
//! started (`prestissimo.exe --headless` next to this executable, or `PRESTISSIMO_PLAYER`), detached, without a
//! window and without any of our handles, and the connection is retried for up to
//! [`LAUNCH_WAIT`].
//!
//! The pipe is opened at the identification level only: whoever serves it can tell who we are,
//! but can never act as us.

use prestissimo_protocol::control::{ControlRequest, ControlResponse};
use anyhow::{anyhow, bail, Context, Result};
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a freshly started player gets to open its pipe.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(8);
/// How long to keep trying while every instance of the pipe is busy (another client is just
/// connecting).
const BUSY_WAIT: Duration = Duration::from_secs(2);
/// The longest response line read (a queue listing is far smaller).
const MAX_RESPONSE: u64 = 16 << 20;

/// What the tools ask the player.
pub trait Player: Send + Sync {
    fn request(&self, request: ControlRequest) -> Result<ControlResponse>;
}

impl<T: Player + ?Sized> Player for Box<T> {
    fn request(&self, request: ControlRequest) -> Result<ControlResponse> {
        (**self).request(request)
    }
}

/// Starts a player; the client then waits for its pipe.
pub type Launcher = Box<dyn Fn() -> Result<()> + Send + Sync>;

pub struct PipeClient {
    name: String,
    conn: Mutex<Option<Conn>>,
    launch: Launcher,
    launch_wait: Duration,
}

struct Conn {
    reader: BufReader<File>,
    writer: File,
}

impl Conn {
    fn new(pipe: File) -> Result<Conn> {
        Ok(Conn { reader: BufReader::new(pipe.try_clone().context("opening the player pipe")?), writer: pipe })
    }

    fn send(&mut self, line: &str) -> std::io::Result<()> {
        self.writer.write_all(line.as_bytes())
    }

    fn receive(&mut self) -> Result<ControlResponse> {
        let mut line = String::new();
        let n = (&mut self.reader).take(MAX_RESPONSE).read_line(&mut line).context("reading the player's answer")?;
        if n == 0 {
            bail!("the player closed the connection");
        }
        serde_json::from_str(line.trim()).with_context(|| format!("the player's answer is not a response: {}", clip(&line, 120)))
    }
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Windows error codes for opening a pipe.
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

/// `SECURITY_IDENTIFICATION` as a pipe client's quality-of-service flag (std adds
/// `SECURITY_SQOS_PRESENT`): the server may learn our identity, never impersonate us.
#[cfg(windows)]
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

fn open(name: &str) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // The name is predictable, so another account could serve it before a player does.
        options.security_qos_flags(SECURITY_IDENTIFICATION);
    }
    options.open(name)
}

impl PipeClient {
    /// The current user's player, started with [`launch_player`] when none is running.
    pub fn new() -> Self {
        Self::with(prestissimo_protocol::control::pipe_name(), Box::new(launch_player), LAUNCH_WAIT)
    }

    /// Any pipe name and launcher (tests).
    pub fn with(name: String, launch: Launcher, launch_wait: Duration) -> Self {
        PipeClient { name, conn: Mutex::new(None), launch, launch_wait }
    }

    /// Opens the pipe; Ok(None) when no player serves it.
    fn try_open(&self) -> Result<Option<File>> {
        let deadline = Instant::now() + BUSY_WAIT;
        loop {
            match open(&self.name) {
                Ok(f) => return Ok(Some(f)),
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => return Ok(None),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => return Err(anyhow!(e).context("connecting to the player")),
            }
        }
    }

    /// A connection to the running player, starting one first when none runs.
    fn connect(&self) -> Result<Conn> {
        if let Some(f) = self.try_open()? {
            return Conn::new(f);
        }
        (self.launch)().context("starting the player")?;
        let deadline = Instant::now() + self.launch_wait;
        let mut pause = Duration::from_millis(10);
        loop {
            match open(&self.name) {
                Ok(f) => return Conn::new(f),
                Err(e) if matches!(e.raw_os_error(), Some(ERROR_FILE_NOT_FOUND | ERROR_PIPE_BUSY)) && Instant::now() < deadline => {
                    // Bounded: only while a player we just started comes up.
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(100));
                }
                Err(e) => bail!("the player did not come up within {} s ({e})", self.launch_wait.as_secs_f64()),
            }
        }
    }
}

impl Default for PipeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl Player for PipeClient {
    fn request(&self, request: ControlRequest) -> Result<ControlResponse> {
        let mut line = serde_json::to_string(&request).context("encoding the request")?;
        line.push('\n');
        let mut slot = lock(&self.conn);
        if let Some(conn) = slot.as_mut() {
            if conn.send(&line).is_ok() {
                let answer = conn.receive();
                if answer.is_err() {
                    // Never resent: the player may have acted on it before it went away.
                    *slot = None;
                }
                return answer;
            }
            // The player went away since the last request (a write to a closed pipe fails before
            // anything is delivered): connect again, starting a new player if need be.
            *slot = None;
        }
        let mut conn = self.connect()?;
        conn.send(&line).context("sending to the player")?;
        let answer = conn.receive()?;
        *slot = Some(conn);
        Ok(answer)
    }
}

/// The player executable: `PRESTISSIMO_PLAYER`, else `prestissimo.exe` next to this executable.
pub fn player_path() -> Result<PathBuf> {
    player_path_from(std::env::var_os("PRESTISSIMO_PLAYER"), std::env::current_exe)
}

/// [`player_path`] from the value of `PRESTISSIMO_PLAYER` and the way to find this executable.
fn player_path_from(am_player: Option<OsString>, this_exe: impl FnOnce() -> std::io::Result<PathBuf>) -> Result<PathBuf> {
    match am_player {
        Some(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => Ok(this_exe().context("locating prestissimo-mcp")?.with_file_name(format!("prestissimo{}", std::env::consts::EXE_SUFFIX))),
    }
}

/// Starts `prestissimo --headless` detached: no window, no console of ours, its own process group, and
/// (when the job we run in allows it) outside our job, so the music outlives this MCP session.
/// It inherits none of our handles: holding the stdio pipes our MCP client gave us would hide
/// our exit from that client for as long as the player runs.
pub fn launch_player() -> Result<()> {
    let program = player_path()?;
    if !program.is_file() {
        bail!("the player {} is missing (set PRESTISSIMO_PLAYER to the path of prestissimo.exe)", program.display());
    }
    let dir = program.parent().filter(|d| !d.as_os_str().is_empty());
    spawn_detached(&program, &["--headless"], dir)
        .map(drop)
        .with_context(|| format!("starting {} --headless", program.display()))
}

/// Starts `program` with `args` as [`launch_player`] starts the player, and returns its process
/// id. Nothing is kept of it: the child is not ours to wait for.
#[cfg(windows)]
pub fn spawn_detached(program: &Path, args: &[&str], dir: Option<&Path>) -> std::io::Result<u32> {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match detached::spawn(program, args, dir, flags | CREATE_BREAKAWAY_FROM_JOB) {
        // A job that forbids breaking away refuses the flag: start it inside the job then.
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => detached::spawn(program, args, dir, flags),
        other => other,
    }
}

#[cfg(not(windows))]
pub fn spawn_detached(program: &Path, args: &[&str], dir: Option<&Path>) -> std::io::Result<u32> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    cmd.spawn().map(|c| c.id())
}

/// CreateProcessW with an explicit list of the handles the child inherits (one NUL handle for
/// its standard input, output and error), through plain Win32 calls: this crate has no Windows
/// bindings. `std::process::Command` cannot do this: it lets the child inherit every inheritable
/// handle of this process, and the stdio pipes an MCP client starts us with are inheritable.
#[cfg(windows)]
mod detached {
    use std::ffi::{c_void, OsStr};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    type Handle = *mut c_void;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        reserved2_len: u16,
        reserved2: *mut u8,
        std_input: Handle,
        std_output: Handle,
        std_error: Handle,
    }

    #[repr(C)]
    struct StartupInfoExW {
        startup_info: StartupInfoW,
        attribute_list: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        process: Handle,
        thread: Handle,
        process_id: u32,
        thread_id: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *const c_void,
            size: usize,
            previous: *mut c_void,
            return_size: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateProcessW(
            application: *const u16,
            command_line: *mut u16,
            process_attributes: *const c_void,
            thread_attributes: *const c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *const c_void,
            current_directory: *const u16,
            startup_info: *const StartupInfoW,
            process_information: *mut ProcessInformation,
        ) -> i32;
        fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    const HANDLE_FLAG_INHERIT: u32 = 1;
    const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// One argument as the C runtime splits a command line.
    pub(super) fn quote(arg: &str) -> String {
        if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
            return arg.to_string();
        }
        let mut out = String::from('"');
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.extend(std::iter::repeat_n('\\', backslashes));
                    out.push(c);
                    backslashes = 0;
                }
            }
        }
        out.extend(std::iter::repeat_n('\\', backslashes * 2));
        out.push('"');
        out
    }

    /// Deletes the attribute list when done with it, whatever happened.
    struct AttributeList(*mut c_void);

    impl Drop for AttributeList {
        fn drop(&mut self) {
            // SAFETY: initialized by InitializeProcThreadAttributeList, deleted once.
            unsafe { DeleteProcThreadAttributeList(self.0) }
        }
    }

    pub(super) fn spawn(program: &Path, args: &[&str], dir: Option<&Path>, flags: u32) -> io::Result<u32> {
        // The child's standard handles: NUL, the only handle it inherits. A handle in the list
        // must be inheritable; this one is ours alone and closed when we return.
        let nul = std::fs::OpenOptions::new().read(true).write(true).open("NUL")?;
        let nul_handle = nul.as_raw_handle();
        // SAFETY: a valid handle we own.
        if unsafe { SetHandleInformation(nul_handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // Declared before the attribute list, so it outlives it, as UpdateProcThreadAttribute needs.
        let inherited: [Handle; 1] = [nul_handle];

        let mut size = 0usize;
        // SAFETY: a null list only asks for the size (the call fails with ERROR_INSUFFICIENT_BUFFER).
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let raw_list = buffer.as_mut_ptr().cast::<c_void>();
        // SAFETY: `buffer` holds `size` bytes, aligned, and outlives the list.
        if unsafe { InitializeProcThreadAttributeList(raw_list, 1, 0, &mut size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let list = AttributeList(raw_list);
        // SAFETY: `inherited` outlives the list (declared before it).
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list.0,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                inherited.as_ptr().cast(),
                std::mem::size_of_val(&inherited),
                null_mut(),
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: all-zero is a valid STARTUPINFOEXW to fill in.
        let mut info: StartupInfoExW = unsafe { std::mem::zeroed() };
        info.startup_info.cb = std::mem::size_of::<StartupInfoExW>() as u32;
        info.startup_info.flags = STARTF_USESTDHANDLES;
        info.startup_info.std_input = nul_handle;
        info.startup_info.std_output = nul_handle;
        info.startup_info.std_error = nul_handle;
        info.attribute_list = list.0;

        let application = wide(program.as_os_str());
        // A path cannot contain a quote, so quoting it whole is exact.
        let mut line = std::ffi::OsString::from("\"");
        line.push(program.as_os_str());
        line.push("\"");
        for arg in args {
            line.push(" ");
            line.push(quote(arg));
        }
        let mut command_line = wide(&line);
        let directory = dir.map(|d| wide(d.as_os_str()));
        // SAFETY: all-zero is a valid PROCESS_INFORMATION to receive into.
        let mut process: ProcessInformation = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is valid for the call; the command line buffer is writable, as
        // CreateProcessW requires.
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                flags | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                directory.as_ref().map_or(null(), |d| d.as_ptr()),
                &info.startup_info,
                &mut process,
            )
        };
        let error = io::Error::last_os_error();
        drop(list);
        drop(nul);
        if created == 0 {
            return Err(error);
        }
        // SAFETY: handles CreateProcessW gave us, closed once.
        unsafe {
            CloseHandle(process.thread);
            CloseHandle(process.process);
        }
        Ok(process.process_id)
    }
}

#[cfg(test)]
pub(crate) mod fake_server {
    //! A stand-in player pipe for tests (plain Win32 calls: this crate has no Windows bindings).

    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_size: u32,
            in_size: u32,
            timeout: u32,
            security: *const c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    const PIPE_ACCESS_DUPLEX: u32 = 3;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
    const ERROR_PIPE_CONNECTED: u32 = 535;

    pub fn unique_name() -> String {
        static N: AtomicUsize = AtomicUsize::new(0);
        format!(r"\\.\pipe\prestissimo-mcp-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
    }

    pub fn instance(wide: &[u16]) -> File {
        // SAFETY: a NUL-terminated name; the handle is checked and then owned.
        let h = unsafe { CreateNamedPipeW(wide.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_REJECT_REMOTE_CLIENTS, 255, 65536, 65536, 0, std::ptr::null()) };
        assert!(!h.is_null() && h as isize != -1, "CreateNamedPipeW failed: {}", std::io::Error::last_os_error());
        File::from(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    /// What the fake player saw.
    #[derive(Default)]
    pub struct Seen {
        pub connections: AtomicUsize,
        pub requests: Mutex<Vec<ControlRequest>>,
    }

    /// Serves `name` until the process ends: each connection gets `answer` for every request,
    /// and is hung up on after `per_connection` requests.
    pub fn start(name: &str, per_connection: usize, answer: fn(&ControlRequest) -> ControlResponse) -> Arc<Seen> {
        start_with(name, per_connection, move |r| Some(answer(r)))
    }

    /// [`start`], where a request `answer` gives None for is read and then hung up on, unanswered.
    pub fn start_with(
        name: &str,
        per_connection: usize,
        answer: impl Fn(&ControlRequest) -> Option<ControlResponse> + Send + Sync + 'static,
    ) -> Arc<Seen> {
        let answer = Arc::new(answer);
        let seen = Arc::new(Seen::default());
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut next = instance(&wide);
        let s = seen.clone();
        std::thread::spawn(move || loop {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: a valid pipe handle.
            let ok = unsafe { ConnectNamedPipe(next.as_raw_handle(), std::ptr::null_mut()) } != 0
                || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
            let pipe = std::mem::replace(&mut next, instance(&wide));
            if !ok {
                continue;
            }
            s.connections.fetch_add(1, Ordering::SeqCst);
            let s = s.clone();
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(pipe.try_clone().unwrap());
                let mut writer = pipe;
                for _ in 0..per_connection {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let request: ControlRequest = serde_json::from_str(&line).unwrap();
                    let response = answer(&request);
                    // Recorded before any hang-up, so a client that saw the hang-up sees it here.
                    lock(&s.requests).push(request);
                    let Some(response) = response else { return };
                    let mut out = serde_json::to_string(&response).unwrap();
                    out.push('\n');
                    if writer.write_all(out.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        });
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::fake_server::{start, start_with, unique_name};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn ok(_: &ControlRequest) -> ControlResponse {
        ControlResponse::Ok
    }

    fn never_launch() -> Launcher {
        Box::new(|| -> Result<()> { panic!("a player is running: nothing should be started") })
    }

    #[test]
    fn requests_go_over_one_kept_connection() {
        let name = unique_name();
        let seen = start(&name, usize::MAX, |r| match r {
            ControlRequest::Queue { limit } => ControlResponse::Queue { current: None, songs: vec![Default::default(); *limit] },
            _ => ControlResponse::Ok,
        });
        let client = PipeClient::with(name, never_launch(), Duration::from_secs(1));
        assert_eq!(client.request(ControlRequest::Pause).unwrap(), ControlResponse::Ok);
        assert_eq!(client.request(ControlRequest::Queue { limit: 2 }).unwrap(), ControlResponse::Queue { current: None, songs: vec![Default::default(); 2] });
        assert_eq!(client.request(ControlRequest::Seek { seconds: 12.5 }).unwrap(), ControlResponse::Ok);
        assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
        assert_eq!(*lock(&seen.requests), [ControlRequest::Pause, ControlRequest::Queue { limit: 2 }, ControlRequest::Seek { seconds: 12.5 }]);
    }

    #[test]
    fn a_player_that_went_away_is_reconnected_to() {
        let name = unique_name();
        // Each connection answers one request and hangs up, like a player that restarted.
        let seen = start(&name, 1, ok);
        let client = PipeClient::with(name, never_launch(), Duration::from_secs(1));
        for _ in 0..3 {
            assert_eq!(client.request(ControlRequest::Next).unwrap(), ControlResponse::Ok);
            // Let the hang-up land before the next write.
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(lock(&seen.requests).len(), 3, "each request delivered once");
        assert_eq!(seen.connections.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn with_no_player_one_is_started_and_waited_for() {
        let name = unique_name();
        let launches = Arc::new(AtomicUsize::new(0));
        let launcher: Launcher = {
            let (name, launches) = (name.clone(), launches.clone());
            Box::new(move || -> Result<()> {
                launches.fetch_add(1, Ordering::SeqCst);
                let name = name.clone();
                // The player takes a moment to open its pipe.
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    start(&name, usize::MAX, ok);
                });
                Ok(())
            })
        };
        let client = PipeClient::with(name, launcher, Duration::from_secs(5));
        let t = Instant::now();
        assert_eq!(client.request(ControlRequest::Resume).unwrap(), ControlResponse::Ok);
        let took = t.elapsed();
        assert_eq!(client.request(ControlRequest::Pause).unwrap(), ControlResponse::Ok);
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert!(took >= Duration::from_millis(150) && took < Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn a_player_that_never_comes_up_is_an_error_within_the_wait() {
        let client = PipeClient::with(unique_name(), Box::new(|| -> Result<()> { Ok(()) }), Duration::from_millis(300));
        let t = Instant::now();
        let err = format!("{:#}", client.request(ControlRequest::NowPlaying).unwrap_err());
        assert!(err.contains("did not come up"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        let failing = PipeClient::with(unique_name(), Box::new(|| -> Result<()> { bail!("no prestissimo.exe") }), Duration::from_millis(300));
        let err = format!("{:#}", failing.request(ControlRequest::NowPlaying).unwrap_err());
        assert!(err.contains("starting the player") && err.contains("no prestissimo.exe"), "{err}");
    }

    #[test]
    fn a_burst_of_1000_requests_over_the_pipe_is_quick() {
        let _budget = crate::budget_lock();
        let name = unique_name();
        start(&name, usize::MAX, ok);
        let client = PipeClient::with(name, never_launch(), Duration::from_secs(1));
        // Largest plausible load: far more tool calls than any AI session makes in a row.
        let t = Instant::now();
        for i in 0..1000 {
            assert_eq!(client.request(ControlRequest::SetVolume { percent: (i % 101) as u8 }).unwrap(), ControlResponse::Ok);
        }
        let took = t.elapsed();
        eprintln!("1,000 pipe round trips: {took:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn a_request_the_player_may_have_received_is_never_sent_again() {
        let name = unique_name();
        // Reads a Next, then hangs up without answering: the player took it and went away.
        let seen = start_with(&name, usize::MAX, |r| match r {
            ControlRequest::Next => None,
            _ => Some(ControlResponse::Ok),
        });
        let client = PipeClient::with(name, never_launch(), Duration::from_secs(1));
        let err = format!("{:#}", client.request(ControlRequest::Next).unwrap_err());
        assert!(err.contains("closed the connection") || err.contains("reading the player's answer"), "{err}");
        assert_eq!(*lock(&seen.requests), [ControlRequest::Next], "delivered once and never resent");
        assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
        // The next request connects again.
        assert_eq!(client.request(ControlRequest::Pause).unwrap(), ControlResponse::Ok);
        assert_eq!(*lock(&seen.requests), [ControlRequest::Next, ControlRequest::Pause]);
        assert_eq!(seen.connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_player_path_is_am_player_else_am_next_to_this_executable() {
        let exe = || Ok(PathBuf::from(r"C:\tools\prestissimo\prestissimo-mcp.exe"));
        let set = player_path_from(Some(r"D:\elsewhere\prestissimo.exe".into()), || -> std::io::Result<PathBuf> { panic!("not consulted") });
        assert_eq!(set.unwrap(), PathBuf::from(r"D:\elsewhere\prestissimo.exe"));
        let next_to_us = PathBuf::from(format!(r"C:\tools\prestissimo\prestissimo{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(player_path_from(None, exe).unwrap(), next_to_us);
        assert_eq!(player_path_from(Some(OsString::new()), exe).unwrap(), next_to_us, "an empty PRESTISSIMO_PLAYER is unset");
        let lost = player_path_from(None, || Err(std::io::Error::other("gone")));
        assert!(format!("{:#}", lost.unwrap_err()).contains("locating prestissimo-mcp"));
    }

    #[test]
    fn command_line_arguments_are_quoted_as_the_c_runtime_splits_them() {
        use super::detached::quote;
        assert_eq!(quote("--headless"), "--headless");
        assert_eq!(quote(""), r#""""#);
        assert_eq!(quote("a b"), r#""a b""#);
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote(r"C:\no\space"), r"C:\no\space");
    }

    /// Plain Win32 calls for the tests below.
    mod win {
        use std::ffi::c_void;

        pub type Handle = *mut c_void;

        #[repr(C)]
        pub struct SecurityAttributes {
            pub length: u32,
            pub descriptor: *mut c_void,
            pub inherit: i32,
        }

        #[link(name = "kernel32")]
        extern "system" {
            pub fn CreatePipe(read: *mut Handle, write: *mut Handle, attributes: *const SecurityAttributes, size: u32) -> i32;
            pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
            pub fn TerminateProcess(process: Handle, code: u32) -> i32;
            pub fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
            pub fn CloseHandle(handle: Handle) -> i32;
            pub fn ConnectNamedPipe(pipe: Handle, overlapped: *mut c_void) -> i32;
            pub fn GetCurrentThread() -> Handle;
        }

        #[link(name = "advapi32")]
        extern "system" {
            pub fn ImpersonateNamedPipeClient(pipe: Handle) -> i32;
            pub fn RevertToSelf() -> i32;
            pub fn OpenThreadToken(thread: Handle, access: u32, as_self: i32, token: *mut Handle) -> i32;
            pub fn GetTokenInformation(token: Handle, class: u32, info: *mut c_void, length: u32, returned: *mut u32) -> i32;
        }

        pub const PROCESS_TERMINATE: u32 = 0x0001;
        pub const SYNCHRONIZE: u32 = 0x0010_0000;
        pub const WAIT_TIMEOUT: u32 = 0x0102;
        pub const TOKEN_QUERY: u32 = 0x0008;
        pub const TOKEN_IMPERSONATION_LEVEL: u32 = 9;
        pub const ERROR_PIPE_CONNECTED: u32 = 535;
    }

    /// Ends a process by id when dropped (a test's helper process must not outlive it).
    struct Kill(u32);

    impl Kill {
        fn alive(&self) -> bool {
            // SAFETY: plain calls; the handle is closed here.
            unsafe {
                let h = win::OpenProcess(win::SYNCHRONIZE, 0, self.0);
                if h.is_null() {
                    return false;
                }
                let running = win::WaitForSingleObject(h, 0) == win::WAIT_TIMEOUT;
                win::CloseHandle(h);
                running
            }
        }
    }

    impl Drop for Kill {
        fn drop(&mut self) {
            // SAFETY: plain calls; the handle is closed here.
            unsafe {
                let h = win::OpenProcess(win::PROCESS_TERMINATE | win::SYNCHRONIZE, 0, self.0);
                if !h.is_null() {
                    win::TerminateProcess(h, 1);
                    win::WaitForSingleObject(h, 5_000);
                    win::CloseHandle(h);
                }
            }
        }
    }

    #[test]
    fn a_started_player_inherits_none_of_our_handles() {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        // An inheritable pipe, like the stdio pipes an MCP client starts prestissimo-mcp with.
        let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
        let inheritable = win::SecurityAttributes { length: std::mem::size_of::<win::SecurityAttributes>() as u32, descriptor: std::ptr::null_mut(), inherit: 1 };
        // SAFETY: out pointers to locals; the handles are owned right after.
        assert_ne!(unsafe { win::CreatePipe(&mut read, &mut write, &inheritable, 0) }, 0, "{}", std::io::Error::last_os_error());
        let read = File::from(unsafe { OwnedHandle::from_raw_handle(read) });
        let write = unsafe { OwnedHandle::from_raw_handle(write) };

        // A long-lived stand-in for the player.
        let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let ping = system.join("System32").join("PING.EXE");
        let pid = spawn_detached(&ping, &["-n", "30", "127.0.0.1"], None).expect("starting ping");
        let child = Kill(pid);
        assert!(child.alive(), "the stand-in runs");

        // The end of the pipe comes only once no process holds its write end.
        drop(write);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let _ = tx.send((&read).read(&mut buf).map_err(|e| e.to_string()));
        });
        let got = rx.recv_timeout(Duration::from_secs(2));
        let still_running = child.alive();
        drop(child);
        assert!(still_running, "the stand-in was still running when the pipe ended");
        assert_eq!(got, Ok(Ok(0)), "the started process holds no handle of ours");
    }

    #[test]
    fn the_player_may_identify_this_client_but_never_impersonate_it() {
        use std::os::windows::io::AsRawHandle;
        let name = unique_name();
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let pipe = super::fake_server::instance(&wide);
        let (tx, rx) = std::sync::mpsc::channel();
        // A server that impersonates its client and reports the level it was allowed.
        std::thread::spawn(move || {
            let h = pipe.as_raw_handle();
            // SAFETY: plain calls on our own pipe handle; the token handle is closed here, and the
            // thread reverts to itself before it ends.
            let level = unsafe {
                if win::ConnectNamedPipe(h, std::ptr::null_mut()) == 0 && std::io::Error::last_os_error().raw_os_error() != Some(win::ERROR_PIPE_CONNECTED as i32) {
                    return;
                }
                // A server can impersonate only once it has read from the pipe.
                let mut line = String::new();
                let _ = BufReader::new(&pipe).read_line(&mut line);
                assert_ne!(win::ImpersonateNamedPipeClient(h), 0, "{}", std::io::Error::last_os_error());
                let mut token = std::ptr::null_mut();
                let opened = win::OpenThreadToken(win::GetCurrentThread(), win::TOKEN_QUERY, 1, &mut token);
                let mut level = u32::MAX;
                let mut returned = 0u32;
                if opened != 0 {
                    win::GetTokenInformation(token, win::TOKEN_IMPERSONATION_LEVEL, (&mut level as *mut u32).cast(), 4, &mut returned);
                    win::CloseHandle(token);
                }
                win::RevertToSelf();
                level
            };
            let _ = tx.send(level);
        });
        let client = open(&name).unwrap();
        (&client).write_all(b"hello\n").unwrap();
        let level = rx.recv_timeout(Duration::from_secs(5)).expect("the server reports");
        // SecurityIdentification is 1; without the flag a server gets SecurityImpersonation (2).
        assert_eq!(level, 1, "identification only");
    }
}
