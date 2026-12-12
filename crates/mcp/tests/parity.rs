//! The relay answers exactly as the stdio server does. Two servers over identical fakes get the
//! same messages: one through an rmcp stdio session (handshake first, over an in-memory pipe,
//! the same transport `prestissimo-mcp` runs on its stdin and stdout), the other one message at a time
//! through [`prestissimo_mcp::dispatch::answer`], as prestissimo-relay answers claude.ai. Every answer, and every
//! command the players were given, must be identical.

mod common;

use prestissimo_mcp::dispatch;
use common::fake_server;
use rmcp::ServiceExt;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
use tokio::io::DuplexStream;

/// A stdio session with a server over the fakes.
struct Stdio {
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
}

impl Stdio {
    async fn start(server: prestissimo_mcp::server::AmServer) -> Stdio {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            let (r, w) = tokio::io::split(theirs);
            if let Ok(service) = server.serve((r, w)).await {
                let _ = service.waiting().await;
            }
        });
        let (r, write) = tokio::io::split(ours);
        Stdio { lines: BufReader::new(r).lines(), write }
    }

    async fn send(&mut self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.write.write_all(line.as_bytes()).await.unwrap();
        self.write.flush().await.unwrap();
    }

    /// The answer to a request (by id).
    async fn answer(&mut self, message: &Value) -> Value {
        self.send(message).await;
        let id = message["id"].clone();
        let wait = async {
            loop {
                let line = self.lines.next_line().await.unwrap().expect("the stdio server answers");
                let v: Value = serde_json::from_str(&line).unwrap();
                if v["id"] == id || v["id"].is_null() {
                    return v;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("the stdio server answers in time")
    }
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn call(id: u64, tool: &str, arguments: Value) -> Value {
    request(id, "tools/call", json!({ "name": tool, "arguments": arguments }))
}

fn initialize(id: u64, version: &str) -> Value {
    request(id, "initialize", json!({ "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "parity", "version": "0" } }))
}

/// Every tool with good arguments, then the ways a call goes wrong.
fn calls() -> Vec<Value> {
    let mut id = 100;
    let mut next = || {
        id += 1;
        id
    };
    vec![
        request(next(), "ping", json!({})),
        request(next(), "tools/list", json!({})),
        call(next(), "now_playing", json!({})),
        call(next(), "play", json!({ "query": "bohemian rhapsody" })),
        call(next(), "play", json!({ "query": "nothing here at all" })),
        call(next(), "play", json!({ "catalog_id": "1440806041" })),
        call(next(), "play_playlist", json!({ "name": "chill" })),
        call(next(), "play_playlist", json!({ "name": "nope" })),
        call(next(), "pause", json!({})),
        call(next(), "resume", json!({})),
        call(next(), "next", json!({})),
        call(next(), "previous", json!({})),
        call(next(), "seek", json!({ "seconds": 61.5 })),
        call(next(), "set_volume", json!({ "percent": 30 })),
        call(next(), "queue", json!({ "limit": 3 })),
        call(next(), "add_to_queue", json!({ "query": "song", "next": true })),
        call(next(), "add_to_queue", json!({ "catalog_id": "123" })),
        call(next(), "search_library", json!({ "query": "song", "limit": 5 })),
        call(next(), "search_catalog", json!({ "query": "song", "limit": 3 })),
        call(next(), "list_playlists", json!({})),
        call(next(), "recently_played", json!({ "limit": 2 })),
        // Tool errors and protocol errors.
        call(next(), "set_volume", json!({ "percent": 250 })),
        call(next(), "seek", json!({})),
        call(next(), "seek", json!({ "seconds": "soon" })),
        call(next(), "play", json!({})),
        call(next(), "lyrics", json!({})),
        request(next(), "tools/call", json!({ "name": "now_playing", "arguments": null })),
        request(next(), "tools/call", json!({})),
        request(next(), "resources/list", json!({})),
        request(next(), "prompts/list", json!({})),
        request(next(), "no/such/method", json!({})),
        // The largest answer a tool gives: the whole queue, 500 songs.
        call(next(), "queue", json!({ "limit": 500 })),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_relay_lists_the_same_tools_and_gives_the_same_results_as_stdio() {
    let (stdio_server, stdio_player) = fake_server();
    let (relay_server, relay_player) = fake_server();
    let mut stdio = Stdio::start(stdio_server).await;

    // The handshake, then the initialized notification (no answer on either side).
    let init = initialize(1, "2025-11-25");
    let over_stdio = stdio.answer(&init).await;
    let over_relay = dispatch::answer(&relay_server, &init).await.expect("initialize is answered");
    assert_eq!(over_relay, over_stdio);
    assert_eq!(over_relay["result"]["serverInfo"]["name"], "prestissimo");
    assert_eq!(over_relay["result"]["protocolVersion"], "2025-11-25");
    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    stdio.send(&initialized).await;
    assert_eq!(dispatch::answer(&relay_server, &initialized).await, None);

    for message in calls() {
        let over_stdio = stdio.answer(&message).await;
        let over_relay = dispatch::answer(&relay_server, &message).await.unwrap_or_else(|| panic!("no answer to {message}"));
        assert_eq!(over_relay, over_stdio, "for {message}");
        assert_eq!(over_relay["id"], message["id"], "the id is echoed");
    }
    assert_eq!(relay_player.requests(), stdio_player.requests(), "both players were told the same");

    // The tool list in detail: all fifteen tools, none about lyrics.
    let list = dispatch::answer(&relay_server, &request(9, "tools/list", json!({}))).await.unwrap();
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 15, "{names:?}");
    assert!(!list.to_string().to_lowercase().contains("lyric"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_versions_are_negotiated_the_same_way() {
    for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25", "2026-07-28", "1999-01-01"] {
        let (stdio_server, _) = fake_server();
        let (relay_server, _) = fake_server();
        let mut stdio = Stdio::start(stdio_server).await;
        let init = initialize(1, version);
        let over_stdio = stdio.answer(&init).await;
        let over_relay = dispatch::answer(&relay_server, &init).await.unwrap();
        assert_eq!(over_relay, over_stdio, "protocol version {version}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_that_get_no_answer_over_stdio_get_none_from_the_relay() {
    let (server, player) = fake_server();
    for silent in [
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 4 } }),
        json!({ "jsonrpc": "2.0", "id": 4, "result": {} }),
        json!({ "jsonrpc": "2.0", "id": 4, "error": { "code": -1, "message": "no" } }),
    ] {
        assert_eq!(dispatch::answer(&server, &silent).await, None, "{silent}");
    }
    // Not JSON-RPC at all: an Invalid Request error, as rmcp answers it over stdio.
    for invalid in [json!([1, 2]), json!("ping"), json!({ "jsonrpc": "2.0", "id": 3 })] {
        let answer = dispatch::answer(&server, &invalid).await.unwrap_or_else(|| panic!("{invalid} is answered"));
        assert_eq!(answer["error"]["code"], -32600, "{answer}");
    }
    assert!(player.requests().is_empty(), "nothing reached the player");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thousand_messages_one_by_one_stay_within_budget() {
    // Largest plausible load: claude.ai never sends this many at once, but a fresh service per
    // message must stay cheap.
    let (server, _) = fake_server();
    let started = Instant::now();
    for i in 0..1_000u64 {
        let answer = dispatch::answer(&server, &call(i, "now_playing", json!({}))).await.unwrap();
        assert_eq!(answer["id"], i);
    }
    let took = started.elapsed();
    eprintln!("1,000 messages answered one by one in {took:?}");
    assert!(took < Duration::from_secs(5), "took {took:?}");
}
