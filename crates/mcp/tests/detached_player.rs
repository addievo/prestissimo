//! The player prestissimo-mcp starts must hold none of prestissimo-mcp's handles. An MCP client learns that prestissimo-mcp
//! has gone from the end of its stdout (and stderr); a player that inherited those pipes would
//! keep them open, and hide prestissimo-mcp's exit, for as long as the music plays.
//!
//! The built prestissimo-mcp is started with stdio pipes, as a client starts it, and a playback tool makes
//! it start a player: the `stand_in_player` example, which only stays alive. Then prestissimo-mcp's stdin
//! is closed, and its stdout and stderr must end within a second of its exit while the stand-in
//! runs on.

use serde_json::{json, Value};
use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long after prestissimo-mcp exits its output may take to end.
const EOF_BUDGET: Duration = Duration::from_secs(1);

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn TerminateProcess(process: *mut c_void, code: u32) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

const PROCESS_TERMINATE: u32 = 0x0001;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_TIMEOUT: u32 = 0x0102;

/// The stand-in player, ended when dropped, whatever the test's outcome.
struct StandIn(u32);

impl StandIn {
    fn alive(&self) -> bool {
        // SAFETY: plain calls; the handle is closed here.
        unsafe {
            let h = OpenProcess(SYNCHRONIZE, 0, self.0);
            if h.is_null() {
                return false;
            }
            let running = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
            CloseHandle(h);
            running
        }
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        // SAFETY: plain calls; the handle is closed here.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, self.0);
            if !h.is_null() {
                TerminateProcess(h, 1);
                WaitForSingleObject(h, 5_000);
                CloseHandle(h);
            }
        }
    }
}

/// What the readers of prestissimo-mcp's output report.
enum Out {
    Line(String),
    StdoutEnded(Instant),
    StderrEnded(Instant),
}

#[test]
fn stdout_ends_when_the_mcp_server_exits_although_the_player_it_started_runs_on() {
    let prestissimo_mcp = PathBuf::from(env!("CARGO_BIN_EXE_prestissimo-mcp"));
    let stand_in = prestissimo_mcp.parent().unwrap().join("examples").join(format!("stand_in_player{}", std::env::consts::EXE_SUFFIX));
    assert!(stand_in.is_file(), "cargo test builds the stand_in_player example at {}", stand_in.display());
    let dir = std::env::temp_dir().join(format!("prestissimo-mcp-detached-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("player.pid");

    let mut child = Command::new(&prestissimo_mcp)
        .env("PRESTISSIMO_PLAYER", &stand_in)
        // A control pipe name of its own, so no real player answers and one is started.
        .env("USERNAME", format!("prestissimo-mcp-detached-test-{}", std::process::id()))
        .env("PRESTISSIMO_DEMO", "1")
        .env("PRESTISSIMO_STAND_IN_PID_FILE", &pid_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting prestissimo-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel::<Out>();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => {
                        let _ = tx.send(Out::Line(l));
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(Out::StdoutEnded(Instant::now()));
        });
    }
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = stderr.read_to_end(&mut sink);
        let _ = tx.send(Out::StderrEnded(Instant::now()));
    });
    // Owns stdin: dropping it closes prestissimo-mcp's input, as a client that goes away does.
    let mut send = move |v: Value| {
        let mut line = v.to_string();
        line.push('\n');
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };

    send(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "detached-test", "version": "0" } }
    }));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Out::Line(l)) if serde_json::from_str::<Value>(&l).is_ok_and(|v| v["id"] == json!(1)) => break,
            Ok(Out::Line(_)) => {}
            Ok(_) => panic!("prestissimo-mcp ended its output before answering initialize"),
            Err(e) => panic!("no initialize answer: {e}"),
        }
    }
    send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    // A playback tool with no player running: prestissimo-mcp starts one.
    send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "pause", "arguments": {} } }));

    // The stand-in is up once it has written its id.
    let deadline = Instant::now() + Duration::from_secs(10);
    let player = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
            break StandIn(pid);
        }
        assert!(Instant::now() < deadline, "prestissimo-mcp did not start the player");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(player.alive());

    // The client goes: prestissimo-mcp exits (within its 1 s shutdown grace for the tool still waiting on
    // the pipe the stand-in never opens).
    drop(send);
    let closed = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(15);
    let exited = loop {
        if child.try_wait().unwrap().is_some() {
            break Instant::now();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("prestissimo-mcp did not exit when its stdin closed");
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    eprintln!("prestissimo-mcp exited {:?} after its stdin closed", exited - closed);
    let (mut stdout_end, mut stderr_end) = (None, None);
    while stdout_end.is_none() || stderr_end.is_none() {
        match rx.recv_timeout((exited + EOF_BUDGET).saturating_duration_since(Instant::now())) {
            Ok(Out::StdoutEnded(t)) => stdout_end = Some(t),
            Ok(Out::StderrEnded(t)) => stderr_end = Some(t),
            Ok(Out::Line(_)) => {}
            Err(_) => break,
        }
    }
    let player_ran_on = player.alive();
    drop(player);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(player_ran_on, "the stand-in player was still running when prestissimo-mcp's output was checked");
    for (what, end) in [("stdout", stdout_end), ("stderr", stderr_end)] {
        let end = end.unwrap_or_else(|| panic!("prestissimo-mcp's {what} did not end within {EOF_BUDGET:?} of its exit: the player holds it"));
        assert!(end <= exited + EOF_BUDGET, "{what} ended {:?} after prestissimo-mcp exited", end.saturating_duration_since(exited));
    }
}
