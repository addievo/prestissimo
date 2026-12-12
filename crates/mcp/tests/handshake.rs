//! The built prestissimo-mcp binary over real stdio: the MCP handshake is answered within 200 ms of
//! starting the process, and the tool list is complete (and has no lyrics tool).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// The handshake budget.
const BUDGET: Duration = Duration::from_millis(200);

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Server {
    fn start() -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_prestissimo-mcp"))
            // Never start a real player from a test.
            .env("PRESTISSIMO_PLAYER", "Z:\\no\\such\\prestissimo.exe")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("starting prestissimo-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        });
        Server { child, stdin, lines }
    }

    fn send(&mut self, v: &Value) {
        let mut line = v.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.flush().unwrap();
    }

    /// The response with this id (notifications in between are skipped).
    fn response(&self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).expect("prestissimo-mcp answers");
            let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout carries only JSON-RPC: {e}: {line}"));
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    fn initialize(&mut self) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "handshake-test", "version": "0" }
            }
        }));
        self.response(1)
    }

    fn stop(mut self) {
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("prestissimo-mcp did not exit when its stdin closed");
    }
}

#[test]
fn initialize_is_answered_within_200_ms_and_the_tools_are_all_there() {
    // A first start of a freshly built binary pays for the antivirus scan of a new file, which
    // is not ours to measure: start it once before timing.
    let warm = Server::start();
    warm.stop();

    let t = Instant::now();
    let mut s = Server::start();
    let init = s.initialize();
    let took = t.elapsed();
    eprintln!("prestissimo-mcp start to initialize answered: {took:?}");
    assert_eq!(init["result"]["serverInfo"]["name"], "prestissimo", "{init}");
    assert!(init["result"]["capabilities"]["tools"].is_object(), "{init}");
    assert!(took < BUDGET, "the handshake took {took:?}");

    s.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    s.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }));
    let list = s.response(2);
    let tools = list["result"]["tools"].as_array().unwrap_or_else(|| panic!("{list}"));
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 15, "{names:?}");
    for want in ["now_playing", "play", "play_playlist", "pause", "resume", "next", "previous", "seek", "set_volume", "queue", "add_to_queue", "search_library", "search_catalog", "list_playlists", "recently_played"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert!(!list.to_string().to_lowercase().contains("lyric"), "no lyrics through remote control");

    // A bad argument is a tool error, and the server keeps serving.
    s.send(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "set_volume", "arguments": { "percent": 250 } } }));
    let bad = s.response(3);
    assert_eq!(bad["result"]["isError"], true, "{bad}");
    assert!(bad["result"]["content"][0]["text"].as_str().unwrap().contains("0 to 100"), "{bad}");
    s.stop();
}
