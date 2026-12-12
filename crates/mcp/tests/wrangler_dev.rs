//! The real relay Worker (`relay/`) under `wrangler dev` on this PC, driven end to end: the relay
//! links to it, an AI client registers, signs in with the approval code (OAuth with PKCE), and
//! calls MCP through `POST /mcp`, answered by the relay with the stdio server's handler over a
//! fake player. Then every grant is revoked and the old token stops working.
//!
//! Ignored by default: it needs Node.js and the Worker's packages (`npm ci` in `relay/`), and
//! takes a while. Nothing is deployed and no account is used: Wrangler runs the Worker locally,
//! with test secrets from a temporary env file.
//!
//! ```powershell
//! .\build.ps1 test --release -p prestissimo-mcp --test wrangler_dev '--' --ignored --nocapture
//! ```

mod common;

use prestissimo_mcp::relay::cli;
use prestissimo_mcp::relay::config::RelayConfig;
use prestissimo_mcp::relay::link::{self, Admin, LinkSettings};
use prestissimo_mcp::relay::log::Log;
use prestissimo_mcp::relay::sys;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SECRET: &str = "d2FuZ2xlci1kZXYtdGVzdC1zZWNyZXQtMDEyMzQ1Njc4OQ";
const CODE: &str = "ABCDEFGHJKMNPQRS";
const REDIRECT_URI: &str = "https://client.example.org/oauth/callback";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let p = std::env::temp_dir().join(format!("prestissimo-wrangler-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("prestissimo")).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // workerd lets go of its state files a moment after it is ended.
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::remove_dir_all(&self.0).is_err() && self.0.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// `wrangler dev` and everything it started, ended when dropped.
struct WranglerDev(Child);

impl Drop for WranglerDev {
    fn drop(&mut self) {
        let _ = Command::new("taskkill").args(["/PID", &self.0.id().to_string(), "/T", "/F"]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        let _ = self.0.wait();
    }
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn form(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| {
        s.bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect::<String>()
    };
    pairs.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).timeout_global(Some(Duration::from_secs(30))).build().into()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn relay_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("relay")
}

/// Waits (bounded) for `check` to hold.
fn wait_for(what: &str, limit: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !check() {
        assert!(Instant::now() < deadline, "{what} did not happen within {limit:?}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
#[ignore = "needs Node.js and `npm ci` in relay/; runs the real Worker locally"]
fn the_real_worker_reaches_the_relay_end_to_end() {
    let dir = relay_dir();
    if !dir.join("node_modules").join("wrangler").join("package.json").is_file() {
        eprintln!("skipped: run `npm ci` in {} first", dir.display());
        return;
    }
    // Removed when the test ends, passed or not (after wrangler dev, which is dropped first).
    let temp_dir = TempDir::new();
    let temp = temp_dir.0.clone();
    let port = free_port();
    let origin = format!("http://127.0.0.1:{port}");

    // The Worker's secrets for this local run only, in a file only this account can read (and
    // not through the environment, which would hand the Worker everything in it).
    let env_file = temp.join("dev.env");
    let mut f = sys::create_owner_only(&env_file).unwrap();
    write!(f, "RELAY_SECRET={SECRET}\nAPPROVAL_CODE={CODE}\n").unwrap();
    drop(f);
    let log = std::fs::File::create(temp.join("wrangler.log")).unwrap();
    let child = Command::new("cmd")
        .args(["/c", "npx", "wrangler", "dev", "--ip", "127.0.0.1", "--port", &port.to_string(), "--persist-to"])
        .arg(temp.join("state"))
        .arg("--env-file")
        .arg(&env_file)
        .args(["--show-interactive-dev-session=false"])
        .current_dir(&dir)
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("starting npx wrangler dev");
    let _wrangler = WranglerDev(child);
    let http = agent();
    let started = Instant::now();
    wait_for("wrangler dev serving", Duration::from_secs(120), || http.get(&format!("{origin}/")).call().is_ok_and(|r| r.status() == 200));
    eprintln!("wrangler dev up after {:?}", started.elapsed());

    // The PC side: relay.json and prestissimo-relay's link, in-process, over a fake player.
    let relay_json = temp.join("prestissimo").join("relay.json");
    let text = json!({ "url": origin, "relay_secret": SECRET, "approval_code": CODE, "worker": "prestissimo-relay-devtst" }).to_string();
    let mut f = sys::create_owner_only(&relay_json).unwrap();
    f.write_all(text.as_bytes()).unwrap();
    drop(f);
    let config = RelayConfig::new(&origin, SECRET).unwrap();
    let (path, log_path) = (relay_json.clone(), temp.join("relay.log"));
    let relay = std::thread::spawn(move || {
        let (server, _) = common::fake_server();
        cli::run_with(&path, server, &LinkSettings::default(), &Log::new(log_path))
    });
    wait_for("the PC link", Duration::from_secs(30), || link::admin(&config, Admin::Status).is_ok_and(|s| s["linked"] == true));

    // An AI client: dynamic registration, then the authorization code flow with PKCE.
    let mut r = http
        .post(&format!("{origin}/register"))
        .header("Content-Type", "application/json")
        .send(
            json!({
                "client_name": "Claude",
                "redirect_uris": [REDIRECT_URI],
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
            })
            .to_string(),
        )
        .unwrap();
    assert_eq!(r.status(), 201);
    let client_id = r.body_mut().read_json::<Value>().unwrap()["client_id"].as_str().unwrap().to_string();
    let verifier = base64url(&[7u8; 32]);
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    let resource = format!("{origin}/mcp");
    let query = form(&[
        ("response_type", "code"),
        ("client_id", &client_id),
        ("redirect_uri", REDIRECT_URI),
        ("state", "s1"),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("scope", "prestissimo"),
        ("resource", &resource),
    ]);
    let authorize = format!("{origin}/authorize?{query}");
    let mut page = http.get(&authorize).call().unwrap();
    assert_eq!(page.status(), 200);
    let cookies: Vec<String> = page
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|c| c.split(';').next().unwrap_or("").to_string())
        .collect();
    let html = page.body_mut().read_to_string().unwrap();
    let handle = html.split("name=\"handle\" value=\"").nth(1).and_then(|rest| rest.split('"').next()).expect("the form has a handle").replace("&#61;", "=");
    let approved = http
        .post(&authorize)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Cookie", &cookies.join("; "))
        .send(form(&[("handle", &handle), ("code", "abcd-efgh jkmn-pqrs"), ("decision", "approve")]))
        .unwrap();
    assert_eq!(approved.status(), 302, "the approval code (any case, dashes, spaces) is taken");
    let location = approved.headers().get("location").unwrap().to_str().unwrap().to_string();
    let query_of = |url: &str, name: &str| {
        let query = url.split_once('?').map_or("", |(_, q)| q);
        query.split('&').find_map(|pair| pair.strip_prefix(&format!("{name}="))).map(percent_decode)
    };
    assert_eq!(query_of(&location, "state").as_deref(), Some("s1"), "{location}");
    let code = query_of(&location, "code").expect("an authorization code");
    let mut token = http
        .post(&format!("{origin}/token"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", &client_id),
            ("code_verifier", &verifier),
            ("resource", &resource),
        ]))
        .unwrap();
    let status = token.status().as_u16();
    let answer = token.body_mut().read_to_string().unwrap_or_default();
    assert_eq!(status, 200, "{answer}");
    let access = serde_json::from_str::<Value>(&answer).unwrap()["access_token"].as_str().unwrap().to_string();

    // MCP through the Worker, answered by the relay on "this PC".
    let mcp = |body: Value| {
        let t = Instant::now();
        let mut r = http
            .post(&resource)
            .header("Authorization", &format!("Bearer {access}"))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .send(body.to_string())
            .unwrap();
        let status = r.status().as_u16();
        let text = r.body_mut().read_to_string().unwrap_or_default();
        (status, text, t.elapsed())
    };
    let (status, text, took) = mcp(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "e2e", "version": "0" } } }));
    assert_eq!(status, 200, "{text}");
    let init: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "prestissimo", "{text}");
    eprintln!("initialize through the real Worker: {took:?}");
    let (status, _, _) = mcp(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    assert_eq!(status, 202, "a notification is accepted with no body");
    let (status, text, _) = mcp(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }));
    assert_eq!(status, 200);
    let tools: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 15);
    assert!(!text.to_lowercase().contains("lyric"));
    let (status, text, took) = mcp(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "now_playing", "arguments": {} } }));
    assert_eq!(status, 200);
    assert!(text.contains("Bohemian Rhapsody"), "{text}");
    assert!(took < Duration::from_secs(2), "a tool call through the relay took {took:?}");

    // Status counts the grant; revoking it ends the token.
    let status = link::admin(&config, Admin::Status).unwrap();
    assert_eq!(status, json!({ "linked": true, "grants": 1 }));
    assert_eq!(link::admin(&config, Admin::RevokeAll).unwrap(), json!({ "revoked": 1 }));
    let (status, _, _) = mcp(json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }));
    assert_eq!(status, 401, "a revoked token is refused");

    // relay.json removed: the relay leaves, and the Worker sees the link go.
    std::fs::remove_file(&relay_json).unwrap();
    wait_for("the relay to stop", Duration::from_secs(10), || relay.is_finished());
    assert!(relay.join().unwrap().is_ok());
    wait_for("the Worker to see the link gone", Duration::from_secs(10), || {
        link::admin(&config, Admin::Status).is_ok_and(|s| s["linked"] == false)
    });
    let relay_log = std::fs::read_to_string(temp.join("relay.log")).unwrap();
    assert!(!relay_log.contains(SECRET) && !relay_log.contains("Bohemian"), "{relay_log}");
}
