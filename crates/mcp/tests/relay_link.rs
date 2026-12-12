//! prestissimo-relay against a fake Worker on this PC that speaks the v1 wire contract
//! (docs/remote-mcp.md): the link and its bearer secret, rpc envelopes and their replies,
//! notifications, malformed frames, the keepalive, a 1,000-envelope burst, dropped and replaced
//! links, a Worker gone silent, a new relay.json, a removed one, one that cannot be read yet, one
//! others can read, a refused secret, and the built prestissimo-relay's admin commands.

mod common;

use prestissimo_mcp::relay::cli;
use prestissimo_mcp::relay::link::LinkSettings;
use prestissimo_mcp::relay::log::Log;
use prestissimo_mcp::relay::sys;
use common::fake_server;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

const SECRET: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const NEW_SECRET: &str = "ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8";

// ---- a temporary %APPDATA% / %LOCALAPPDATA% ------------------------------------------------

struct Temp(PathBuf);

impl Temp {
    fn new(tag: &str) -> Temp {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!("prestissimo-relay-test-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("Roaming").join("prestissimo")).unwrap();
        std::fs::create_dir_all(p.join("Local")).unwrap();
        Temp(p)
    }
    fn appdata(&self) -> PathBuf {
        self.0.join("Roaming")
    }
    fn local(&self) -> PathBuf {
        self.0.join("Local")
    }
    fn relay_json(&self) -> PathBuf {
        self.appdata().join("prestissimo").join("relay.json")
    }
    fn log(&self) -> PathBuf {
        self.local().join("prestissimo").join("relay.log")
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn relay_json_text(addr: SocketAddr, secret: &str) -> String {
    format!(
        "{{\"url\": \"http://{addr}\", \"relay_secret\": \"{secret}\", \"approval_code\": \"ABCDEFGHJKMNPQRS\", \"worker\": \"prestissimo-relay-abcdef\"}}"
    )
}

/// Writes relay.json as `prestissimo connect` does: owner-only from creation, renamed into place.
fn write_relay_json(path: &Path, text: &str) {
    let tmp = path.with_file_name(format!(".relay.json.{}.prestissimo-tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = sys::create_owner_only(&tmp).unwrap();
    f.write_all(text.as_bytes()).unwrap();
    f.sync_all().unwrap();
    drop(f);
    std::fs::rename(&tmp, path).unwrap();
}

// ---- the fake Worker -----------------------------------------------------------------------

/// One PC link the fake Worker accepted.
struct Conn {
    auth: String,
    ws: WebSocketStream<TcpStream>,
    at: Instant,
}

impl Conn {
    async fn send(&mut self, text: &str) {
        self.ws.send(Message::text(text.to_string())).await.unwrap();
    }

    async fn rpc(&mut self, id: &str, message: Value) {
        self.send(&json!({ "type": "rpc", "id": id, "message": message }).to_string()).await;
    }

    /// The next frame from the PC that is not a keepalive (those are answered here).
    async fn next_reply(&mut self) -> Value {
        let wait = async {
            loop {
                match self.ws.next().await {
                    Some(Ok(Message::Text(t))) => {
                        let v: Value = serde_json::from_str(t.as_str()).expect("the PC sends JSON");
                        if v["type"] == "ping" {
                            assert_eq!(t.as_str(), r#"{"type":"ping"}"#, "the exact keepalive text");
                            self.send(r#"{"type":"pong"}"#).await;
                            continue;
                        }
                        return v;
                    }
                    Some(Ok(_)) => continue,
                    other => panic!("the link ended: {other:?}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("a reply in time")
    }

    /// The next keepalive.
    async fn next_ping(&mut self) -> Duration {
        let t = Instant::now();
        let wait = async {
            loop {
                match self.ws.next().await {
                    Some(Ok(Message::Text(t))) if t.as_str() == r#"{"type":"ping"}"# => return,
                    Some(Ok(Message::Text(t))) => panic!("expected a ping, got {t}"),
                    Some(Ok(_)) => continue,
                    other => panic!("the link ended: {other:?}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait).await.expect("a ping in time");
        t.elapsed()
    }

    /// Waits for the PC to close the link; its close code.
    async fn closed_by_pc(&mut self) -> Option<u16> {
        let wait = async {
            loop {
                match self.ws.next().await {
                    Some(Ok(Message::Close(frame))) => return frame.map(|f| u16::from(f.code)),
                    Some(Ok(_)) => continue,
                    _ => return None,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait).await.expect("the PC closes the link in time")
    }

    async fn close(&mut self, code: u16) {
        let _ = self.ws.send(Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: "test".into() }))).await;
    }
}

struct Worker {
    addr: SocketAddr,
    links: mpsc::UnboundedReceiver<Conn>,
    /// Every attempt at /relay/connect: when, and whether its secret was taken.
    attempts: Arc<Mutex<Vec<(Instant, bool)>>>,
    /// The secret it takes; others get 401.
    secret: Arc<Mutex<String>>,
}

impl Worker {
    async fn start(secret: &str) -> Worker {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, links) = mpsc::unbounded_channel();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let secret = Arc::new(Mutex::new(secret.to_string()));
        let (a, s) = (attempts.clone(), secret.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (tx, a, s) = (tx.clone(), a.clone(), s.clone());
                tokio::spawn(async move {
                    let _ = serve(stream, tx, a, s).await;
                });
            }
        });
        Worker { addr, links, attempts, secret }
    }

    async fn next_link(&mut self) -> Conn {
        tokio::time::timeout(Duration::from_secs(10), self.links.recv()).await.expect("the PC links in time").unwrap()
    }

    /// No new link within `wait`.
    async fn no_link_within(&mut self, wait: Duration) {
        if let Ok(Some(_)) = tokio::time::timeout(wait, self.links.recv()).await {
            panic!("the PC linked when it should not have");
        }
    }
}

/// Reads an HTTP request head byte by byte (so no WebSocket bytes are taken with it).
async fn read_head(stream: &mut TcpStream) -> Option<(String, String, HashMap<String, String>)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.ok()? == 0 || head.len() > 16 * 1024 {
            return None;
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    Some((method, path, headers))
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let text = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve(
    mut stream: TcpStream,
    links: mpsc::UnboundedSender<Conn>,
    attempts: Arc<Mutex<Vec<(Instant, bool)>>>,
    secret: Arc<Mutex<String>>,
) -> Option<()> {
    let (method, path, headers) = read_head(&mut stream).await?;
    let auth = headers.get("authorization").cloned().unwrap_or_default();
    let authorized = auth == format!("Bearer {}", secret.lock().unwrap());
    match (method.as_str(), path.as_str()) {
        ("GET", "/relay/connect") => {
            attempts.lock().unwrap().push((Instant::now(), authorized));
            if !authorized {
                respond(&mut stream, "401 Unauthorized", r#"{"error":"unauthorized"}"#).await;
                return None;
            }
            let key = headers.get("sec-websocket-key")?;
            let accept = derive_accept_key(key.as_bytes());
            let reply = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
            stream.write_all(reply.as_bytes()).await.ok()?;
            let ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
            links.send(Conn { auth, ws, at: Instant::now() }).ok()?;
        }
        (_, "/relay/status" | "/relay/revoke-all") if !authorized => respond(&mut stream, "401 Unauthorized", r#"{"error":"unauthorized"}"#).await,
        ("GET", "/relay/status") => respond(&mut stream, "200 OK", r#"{"linked": false, "grants": 2, "extra": "ignored"}"#).await,
        ("POST", "/relay/revoke-all") => respond(&mut stream, "200 OK", r#"{"revoked": 2}"#).await,
        _ => respond(&mut stream, "404 Not Found", "{}").await,
    }
    Some(())
}

fn fast() -> LinkSettings {
    LinkSettings {
        ping_every: Duration::from_millis(150),
        silence_limit: Duration::from_secs(5),
        backoff_unit: Duration::from_millis(20),
        backoff_cap: Duration::from_millis(300),
        connect_timeout: Duration::from_secs(5),
        stable_after: Duration::from_secs(60),
        max_in_flight: 16,
    }
}

/// Runs the relay for `temp`'s relay.json on a thread of its own (it builds its own runtime, as
/// prestissimo-relay does).
fn start_relay(temp: &Temp, settings: LinkSettings) -> std::thread::JoinHandle<anyhow::Result<prestissimo_mcp::relay::link::Ended>> {
    let (path, log) = (temp.relay_json(), temp.log());
    std::thread::spawn(move || {
        let (server, _) = fake_server();
        cli::run_with(&path, server, &settings, &Log::new(log))
    })
}

/// Waits (bounded) for the relay thread to end.
async fn ended(relay: std::thread::JoinHandle<anyhow::Result<prestissimo_mcp::relay::link::Ended>>, within: Duration) -> anyhow::Result<prestissimo_mcp::relay::link::Ended> {
    let deadline = Instant::now() + within;
    while !relay.is_finished() {
        assert!(Instant::now() < deadline, "the relay did not stop within {within:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    relay.join().unwrap()
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_link_answers_rpcs_and_survives_drops_replacement_and_a_new_secret() {
    let temp = Temp::new("link");
    let mut worker = Worker::start(SECRET).await;
    write_relay_json(&temp.relay_json(), &relay_json_text(worker.addr, SECRET));
    let relay = start_relay(&temp, fast());

    let mut link = worker.next_link().await;
    assert_eq!(link.auth, format!("Bearer {SECRET}"), "the secret is the bearer token");

    // initialize, then a notification (no reply), then ping: ids are echoed.
    link.rpc("e1", request(1, "initialize", json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "claude-ai", "version": "1" } })))
        .await;
    let reply = link.next_reply().await;
    assert_eq!(reply["type"], "rpc_result");
    assert_eq!(reply["id"], "e1");
    assert_eq!(reply["message"]["id"], 1);
    assert_eq!(reply["message"]["result"]["serverInfo"]["name"], "prestissimo");
    link.rpc("n1", json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;
    link.rpc("e2", request(2, "ping", json!({}))).await;
    let reply = link.next_reply().await;
    assert_eq!(reply["id"], "e2", "the notification got no reply: {reply}");
    assert_eq!(reply["message"], json!({ "jsonrpc": "2.0", "id": 2, "result": {} }));

    // The same JSON-RPC id from two AI clients: told apart by the envelope id.
    link.rpc("same-a", request(7, "tools/list", json!({}))).await;
    link.rpc("same-b", request(7, "tools/call", json!({ "name": "now_playing", "arguments": {} }))).await;
    let mut got = HashMap::new();
    for _ in 0..2 {
        let r = link.next_reply().await;
        got.insert(r["id"].as_str().unwrap().to_string(), r["message"].clone());
    }
    let tools = got["same-a"]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 15);
    assert!(!got["same-a"].to_string().to_lowercase().contains("lyric"));
    assert!(got["same-b"]["result"]["content"][0]["text"].as_str().unwrap().contains("Bohemian Rhapsody"));

    // Malformed frames are ignored, and the link keeps answering.
    for junk in ["garbage", "{}", "[]", r#"{"type":"rpc"}"#, r#"{"type":"rpc","id":5,"message":{}}"#, r#"{"type":"something"}"#, r#"{"type":"pong"}"#] {
        link.send(junk).await;
    }
    link.ws.send(Message::binary(vec![1u8, 2, 3])).await.unwrap();
    link.rpc("e3", request(3, "ping", json!({}))).await;
    assert_eq!(link.next_reply().await["id"], "e3");

    // The keepalive comes on time.
    let gap = link.next_ping().await;
    assert!(gap < Duration::from_secs(2), "{gap:?}");
    link.send(r#"{"type":"pong"}"#).await;

    // A burst of 1,000 envelopes: every one answered once, under budget.
    let started = Instant::now();
    for i in 0..1_000u64 {
        link.rpc(&format!("b{i}"), request(i, "tools/call", json!({ "name": "now_playing", "arguments": {} }))).await;
    }
    let mut seen = HashSet::new();
    while seen.len() < 1_000 {
        let r = link.next_reply().await;
        let id = r["id"].as_str().unwrap().to_string();
        let n: u64 = id[1..].parse().unwrap();
        assert_eq!(r["message"]["id"], n, "the JSON-RPC id inside is the one sent");
        assert!(seen.insert(id), "answered twice");
    }
    let took = started.elapsed();
    eprintln!("1,000-envelope burst answered in {took:?}");
    assert!(took < Duration::from_secs(5), "the burst took {took:?}");

    // The Worker drops the link: the relay is back within the first backoff steps.
    let dropped_at = Instant::now();
    link.close(1011).await;
    drop(link);
    let mut link = worker.next_link().await;
    let back = link.at - dropped_at;
    assert!(back < Duration::from_secs(2), "relinked after {back:?}");
    link.rpc("after-drop", request(4, "ping", json!({}))).await;
    assert_eq!(link.next_reply().await["id"], "after-drop");

    // Replaced by another link (code 4000): the relay waits the longest step before trying again.
    let replaced_at = Instant::now();
    link.close(4000).await;
    drop(link);
    let link = worker.next_link().await;
    let waited = link.at - replaced_at;
    assert!(waited >= Duration::from_millis(230), "a replaced link waits the longest step, not {waited:?}");

    // A new secret in relay.json: the relay leaves the old link and links with the new one.
    let mut link = link;
    *worker.secret.lock().unwrap() = NEW_SECRET.to_string();
    write_relay_json(&temp.relay_json(), &relay_json_text(worker.addr, NEW_SECRET));
    assert_eq!(link.closed_by_pc().await, Some(1000), "closed normally");
    let mut link = worker.next_link().await;
    assert_eq!(link.auth, format!("Bearer {NEW_SECRET}"));
    link.rpc("new", request(5, "ping", json!({}))).await;
    assert_eq!(link.next_reply().await["id"], "new");

    // relay.json removed: the relay closes the link and ends cleanly, without polling for it.
    let removed_at = Instant::now();
    std::fs::remove_file(temp.relay_json()).unwrap();
    assert_eq!(link.closed_by_pc().await, Some(1000));
    let result = ended(relay, Duration::from_secs(5)).await;
    assert!(matches!(result, Ok(prestissimo_mcp::relay::link::Ended::Removed)), "{result:?}");
    eprintln!("stopped {:?} after relay.json was removed", removed_at.elapsed());
    worker.no_link_within(Duration::from_millis(300)).await;

    // The log tells what happened, and never a secret or a message.
    let log = std::fs::read_to_string(temp.log()).unwrap();
    assert!(log.contains(&format!("linked to {}", worker.addr)), "{log}");
    assert!(log.contains("code 4000") && log.contains("relay.json changed") && log.contains("relay.json was removed"), "{log}");
    for never in [SECRET, NEW_SECRET, "now_playing", "tools/list", "Bohemian", "initialize", "rpc_result", "ABCDEFGHJKMNPQRS"] {
        assert!(!log.contains(never), "the log shows {never}:\n{log}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_json_other_accounts_can_read_is_refused() {
    let temp = Temp::new("readable");
    let mut worker = Worker::start(SECRET).await;
    // Owner plus Everyone (read).
    let sddl = format!("D:P(A;;FA;;;{})(A;;FR;;;WD)", sys::user_sid().unwrap());
    let mut f = sys::create_with_sddl(&temp.relay_json(), &sddl).unwrap();
    f.write_all(relay_json_text(worker.addr, SECRET).as_bytes()).unwrap();
    drop(f);
    let relay = start_relay(&temp, fast());
    let result = ended(relay, Duration::from_secs(5)).await;
    let e = result.expect_err("the relay refuses to run");
    assert!(format!("{e:#}").contains("other accounts"), "{e:#}");
    worker.no_link_within(Duration::from_millis(300)).await;
    let log = std::fs::read_to_string(temp.log()).unwrap();
    assert!(log.contains("other accounts") && !log.contains(SECRET), "{log}");

    // No relay.json at all: nothing to do, and a clean end.
    let empty = Temp::new("none");
    let result = ended(start_relay(&empty, fast()), Duration::from_secs(5)).await;
    assert!(matches!(result, Ok(prestissimo_mcp::relay::link::Ended::Removed)), "{result:?}");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_json_that_cannot_be_read_yet_is_tried_again_until_it_can() {
    use std::os::windows::fs::OpenOptionsExt;
    let temp = Temp::new("locked");
    let mut worker = Worker::start(SECRET).await;
    write_relay_json(&temp.relay_json(), &relay_json_text(worker.addr, SECRET));
    // Held open with no sharing, as a virus scanner might at sign-in: prestissimo-relay sees the file but
    // cannot read it yet.
    let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(temp.relay_json()).unwrap();
    assert!(std::fs::read_to_string(temp.relay_json()).is_err(), "the lock keeps readers out");
    let relay = start_relay(&temp, fast());
    worker.no_link_within(Duration::from_millis(700)).await;
    assert!(!relay.is_finished(), "a relay.json that cannot be read yet does not stop prestissimo-relay");

    let readable = Instant::now();
    drop(lock);
    let mut link = worker.next_link().await;
    let took = link.at.saturating_duration_since(readable);
    eprintln!("linked {took:?} after relay.json could be read");
    assert!(took < Duration::from_secs(2), "linked {took:?} after relay.json could be read");
    link.rpc("e1", request(1, "ping", json!({}))).await;
    assert_eq!(link.next_reply().await["id"], "e1");

    std::fs::remove_file(temp.relay_json()).unwrap();
    let result = ended(relay, Duration::from_secs(5)).await;
    assert!(matches!(result, Ok(prestissimo_mcp::relay::link::Ended::Removed)), "{result:?}");
    let log = std::fs::read_to_string(temp.log()).unwrap();
    assert!(log.contains("relay.json could not be read") && log.contains("linked to"), "{log}");
    assert!(!log.contains(SECRET), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_gone_silent_is_dropped_at_the_silence_limit_not_at_the_next_ping() {
    // Keepalives every 3 s but a 400 ms silence limit: a check made only when a ping is due
    // would hold the dead link for 3 s.
    let temp = Temp::new("silent");
    let mut worker = Worker::start(SECRET).await;
    write_relay_json(&temp.relay_json(), &relay_json_text(worker.addr, SECRET));
    let settings = LinkSettings { ping_every: Duration::from_secs(3), silence_limit: Duration::from_millis(400), ..fast() };
    let relay = start_relay(&temp, settings);

    // This link is accepted and then never says anything.
    let silent = worker.next_link().await;
    let mut link = worker.next_link().await;
    let gap = link.at - silent.at;
    eprintln!("a silent link was dropped and replaced after {gap:?}");
    assert!(gap >= Duration::from_millis(380), "dropped before the silence limit: {gap:?}");
    assert!(gap < Duration::from_millis(1500), "a silent link lingered {gap:?} (limit 400 ms, pings every 3 s)");
    drop(silent);

    // A Worker that keeps talking keeps the link, well past the silence limit: every frame
    // counts, not only a pong.
    let busy_until = Instant::now() + Duration::from_millis(1200);
    let mut n = 0u64;
    while Instant::now() < busy_until {
        n += 1;
        link.rpc(&format!("k{n}"), request(n, "ping", json!({}))).await;
        assert_eq!(link.next_reply().await["id"], format!("k{n}"));
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(worker.links.try_recv().is_err(), "a link that talks is never taken as dead");

    std::fs::remove_file(temp.relay_json()).unwrap();
    assert_eq!(link.closed_by_pc().await, Some(1000));
    assert!(matches!(ended(relay, Duration::from_secs(5)).await, Ok(prestissimo_mcp::relay::link::Ended::Removed)));
    let log = std::fs::read_to_string(temp.log()).unwrap();
    assert!(log.contains("nothing from the Worker for 0."), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_secret_is_tried_again_on_the_backoff_schedule() {
    let temp = Temp::new("refused");
    let worker = Worker::start("not-the-secret-the-pc-has-at-all-000000000").await;
    write_relay_json(&temp.relay_json(), &relay_json_text(worker.addr, SECRET));
    let relay = start_relay(&temp, fast());
    // Attempts at about 0, 20, 40, 80, 160, 300, 300 ms apart (less up to a fifth each).
    let deadline = Instant::now() + Duration::from_secs(10);
    while worker.attempts.lock().unwrap().len() < 7 {
        assert!(Instant::now() < deadline, "too few attempts");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let attempts = worker.attempts.lock().unwrap().clone();
    assert!(attempts.iter().all(|(_, ok)| !ok));
    let gaps: Vec<Duration> = attempts.windows(2).map(|w| w[1].0 - w[0].0).collect();
    eprintln!("gaps between refused attempts: {gaps:?}");
    for (n, gap) in gaps.iter().take(6).enumerate() {
        let step = Duration::from_millis(20 * (1 << n)).min(Duration::from_millis(300));
        assert!(*gap >= step.mul_f64(0.75), "gap {n} is {gap:?}, its step {step:?}");
    }
    std::fs::remove_file(temp.relay_json()).unwrap();
    assert!(ended(relay, Duration::from_secs(5)).await.is_ok());
    let log = std::fs::read_to_string(temp.log()).unwrap();
    assert!(log.contains("refused the relay secret (HTTP 401)"), "{log}");
    assert!(!log.contains(SECRET));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_built_relay_answers_its_admin_commands_on_redirected_output() {
    let temp = Temp::new("admin");
    let worker = Worker::start(SECRET).await;
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_prestissimo-relay"))
            .args(args)
            .env("APPDATA", temp.appdata())
            .env("LOCALAPPDATA", temp.local())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };

    let (code, _, err) = tokio::task::block_in_place(|| run(&["status"]));
    assert_eq!(code, Some(cli::EXIT_NOT_SET_UP as i32), "{err}");
    assert!(err.contains("prestissimo connect claude-web"), "{err}");

    write_relay_json(&temp.relay_json(), &relay_json_text(worker.addr, SECRET));
    let (code, out, err) = tokio::task::block_in_place(|| run(&["status"]));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(serde_json::from_str::<Value>(out.trim()).unwrap(), json!({ "linked": false, "grants": 2 }));
    let (code, out, err) = tokio::task::block_in_place(|| run(&["revoke-all"]));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(serde_json::from_str::<Value>(out.trim()).unwrap(), json!({ "revoked": 2 }));

    *worker.secret.lock().unwrap() = NEW_SECRET.to_string();
    let (code, out, err) = tokio::task::block_in_place(|| run(&["status"]));
    assert_eq!(code, Some(1));
    assert!(err.contains("401") && !err.contains(SECRET) && !out.contains(SECRET), "{err}");

    let (code, _, err) = tokio::task::block_in_place(|| run(&["bogus"]));
    assert_eq!(code, Some(2));
    assert!(err.contains("prestissimo-relay status"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "network: checks the TLS setup against a public HTTPS host (no Worker, a made-up secret)"]
async fn tls_with_the_mozilla_roots_reaches_a_real_https_host() {
    // cloudflare.com serves no relay: the answer is an HTTP error, which proves the TLS handshake
    // (rustls, aws-lc-rs, webpki roots) worked. A TLS failure reads differently.
    let config = prestissimo_mcp::relay::config::RelayConfig::new("https://cloudflare.com", "not-a-real-relay-secret-0000000000000000000").unwrap();
    let error = prestissimo_mcp::relay::link::connect(&config).await.err().expect("cloudflare.com is not a relay");
    eprintln!("{error}");
    assert!(error.starts_with("the Worker answered HTTP") || error.contains("refused the relay secret"), "{error}");
}
