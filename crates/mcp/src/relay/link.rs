//! The PC end of the relay link, exactly as docs/remote-mcp.md "Wire contract (v1)" fixes it.
//!
//! - `GET /relay/connect` upgraded to a WebSocket, with `Authorization: Bearer <RELAY_SECRET>`.
//! - Worker to PC: `{"type":"rpc","id":"<opaque>","message":<JSON-RPC>}`. Each is answered on its
//!   own ([`crate::dispatch`]: the stdio server's handler, no session) with
//!   `{"type":"rpc_result","id":"<same id>","message":<JSON-RPC response>}`; a notification gets
//!   nothing. Anything else (not JSON, another type, no id) is ignored.
//! - The PC sends `{"type":"ping"}` every 30 s; the Worker answers `{"type":"pong"}`. A link that
//!   has said nothing for [`LinkSettings::silence_limit`] is taken as dead.
//! - A dropped link is tried again after 1 s, doubling to 60 s, with jitter ([`backoff`]). A link
//!   closed with code 4000 was replaced by another prestissimo-relay: this one waits the longest step.
//!
//! relay.json is read again before each attempt and whenever it changes: a new secret or URL
//! relinks at once, and a removed relay.json ends the link (and prestissimo-relay).

use super::config::{self, NotPrivate, RelayConfig};
use super::log::Log;
use crate::dispatch;
use crate::server::AmServer;
use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Semaphore};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

/// The keepalive, byte for byte: the Worker answers it without waking (hibernation
/// auto-response), which matches the exact text.
pub const PING: &str = r#"{"type":"ping"}"#;
/// The close code of a link replaced by a newer one.
pub const REPLACED: u16 = 4000;
/// The largest frame taken (the Worker refuses MCP bodies over 256 KB).
pub const MAX_MESSAGE: usize = 1 << 20;
/// The longest envelope id echoed back.
const MAX_ID: usize = 1024;
/// Jitter takes up to this share off a backoff step.
const JITTER: f64 = 0.2;
/// An attempt number past which every step is the longest.
const LONGEST: u32 = 16;

pub type Link = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// One frame from the Worker.
#[derive(Debug, PartialEq)]
pub enum Frame {
    Rpc { id: String, message: Value },
    Pong,
    /// Anything else, ignored.
    Other,
}

pub fn parse_frame(text: &str) -> Frame {
    let Ok(Value::Object(mut v)) = serde_json::from_str::<Value>(text) else { return Frame::Other };
    match v.get("type").and_then(Value::as_str) {
        Some("rpc") => {
            let id = match v.get("id").and_then(Value::as_str) {
                Some(id) if !id.is_empty() && id.len() <= MAX_ID => id.to_string(),
                _ => return Frame::Other,
            };
            match v.remove("message") {
                Some(message) => Frame::Rpc { id, message },
                None => Frame::Other,
            }
        }
        Some("pong") => Frame::Pong,
        _ => Frame::Other,
    }
}

/// `{"type":"rpc_result","id":...,"message":...}`.
pub fn reply_frame(id: &str, message: Value) -> String {
    let mut v = Map::new();
    v.insert("type".into(), Value::from("rpc_result"));
    v.insert("id".into(), Value::from(id));
    v.insert("message".into(), message);
    Value::Object(v).to_string()
}

/// The reply to one frame from the Worker, if it gets one.
pub async fn handle_frame(server: &AmServer, text: &str) -> Option<String> {
    match parse_frame(text) {
        Frame::Rpc { id, message } => dispatch::answer(server, &message).await.map(|answer| reply_frame(&id, answer)),
        Frame::Pong | Frame::Other => None,
    }
}

/// The wait before attempt `attempt` (0 for the first retry): `unit` doubling up to `cap`, less
/// up to a fifth of it by `jitter` (0 to 1), so links dropped together do not come back together.
pub fn backoff(attempt: u32, unit: Duration, cap: Duration, jitter: f64) -> Duration {
    let base = unit.saturating_mul(1u32 << attempt.min(LONGEST)).min(cap);
    let jitter = if jitter.is_finite() { jitter.clamp(0.0, 1.0) } else { 0.0 };
    base.mul_f64(1.0 - JITTER * jitter)
}

/// A number from 0 to 1 for [`backoff`] (not for anything secret).
pub fn jitter() -> f64 {
    let n = std::collections::hash_map::RandomState::new().build_hasher().finish();
    (n >> 11) as f64 / (1u64 << 53) as f64
}

/// The link's timings; the defaults are the contract's.
#[derive(Clone, Debug)]
pub struct LinkSettings {
    pub ping_every: Duration,
    /// No frame at all for this long (two pings unanswered and more): the link is dead.
    pub silence_limit: Duration,
    pub backoff_unit: Duration,
    pub backoff_cap: Duration,
    pub connect_timeout: Duration,
    /// A link that lasted this long starts the backoff afresh when it drops.
    pub stable_after: Duration,
    /// Messages answered at the same time; more wait their turn.
    pub max_in_flight: usize,
}

impl Default for LinkSettings {
    fn default() -> Self {
        LinkSettings {
            ping_every: Duration::from_secs(30),
            silence_limit: Duration::from_secs(75),
            backoff_unit: Duration::from_secs(1),
            backoff_cap: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(20),
            stable_after: Duration::from_secs(60),
            max_in_flight: 16,
        }
    }
}

/// Why [`run_link`] returned.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// relay.json was removed (`prestissimo connect claude-web --remove`).
    Removed,
}

enum LinkEnd {
    Dropped(String),
    Replaced,
    Changed,
}

/// Keeps the link up until relay.json is removed. `changes` gets a message whenever relay.json
/// may have changed (None: no watch; relay.json is then read before each attempt only). An Err
/// is a relay.json other accounts can read: the relay refuses to run with it.
pub async fn run_link(
    config_path: &Path,
    server: &AmServer,
    settings: &LinkSettings,
    mut changes: Option<mpsc::UnboundedReceiver<()>>,
    log: &Log,
) -> Result<Ended> {
    let mut attempt: u32 = 0;
    loop {
        let config = match config::load(config_path) {
            Ok(Some(c)) => Some(c),
            Ok(None) => {
                log.line("relay.json was removed: stopping");
                return Ok(Ended::Removed);
            }
            Err(e) if e.downcast_ref::<NotPrivate>().is_some() => {
                log.line(&format!("{e:#}"));
                return Err(e);
            }
            // Unreadable for now (being scanned, say): try again later.
            Err(e) => {
                log.line(&format!("relay.json could not be read: {e:#}"));
                None
            }
        };
        if let Some(config) = config {
            let host = config.host().to_string();
            match tokio::time::timeout(settings.connect_timeout, connect(&config)).await {
                Err(_) => log.line(&format!("no answer from {host} within {} s", settings.connect_timeout.as_secs())),
                Ok(Err(why)) => log.line(&format!("could not link to {host}: {why}")),
                Ok(Ok(link)) => {
                    log.line(&format!("linked to {host}"));
                    let since = Instant::now();
                    let end = serve_link(link, server, settings, &config, config_path, &mut changes).await;
                    if since.elapsed() >= settings.stable_after {
                        attempt = 0;
                    }
                    match end {
                        LinkEnd::Changed => {
                            log.line("relay.json changed: linking again");
                            attempt = 0;
                            continue;
                        }
                        LinkEnd::Replaced => {
                            log.line("another prestissimo-relay took over the link (code 4000): trying again later");
                            attempt = LONGEST;
                        }
                        LinkEnd::Dropped(why) => log.line(&format!("link dropped after {} s: {why}", since.elapsed().as_secs())),
                    }
                }
            }
        }
        let delay = backoff(attempt, settings.backoff_unit, settings.backoff_cap, jitter());
        attempt = attempt.saturating_add(1).min(LONGEST);
        log.line(&format!("linking again in {:.1} s", delay.as_secs_f64()));
        let changed = tokio::select! {
            _ = tokio::time::sleep(delay) => false,
            _ = next_change(&mut changes) => true,
        };
        if changed {
            // A new relay.json (or none): look at it right away.
            attempt = 0;
        }
    }
}

/// The next word that relay.json may have changed; never, without a watch. A watch that ended
/// (its folder went away) says so once.
async fn next_change(changes: &mut Option<mpsc::UnboundedReceiver<()>>) {
    match changes {
        Some(rx) => {
            if rx.recv().await.is_none() {
                *changes = None;
            }
        }
        None => std::future::pending().await,
    }
}

async fn serve_link(
    link: Link,
    server: &AmServer,
    settings: &LinkSettings,
    current: &RelayConfig,
    config_path: &Path,
    changes: &mut Option<mpsc::UnboundedReceiver<()>>,
) -> LinkEnd {
    let (mut sink, mut stream) = link.split();
    let (out, mut replies) = mpsc::channel::<String>(256);
    let permits = Arc::new(Semaphore::new(settings.max_in_flight.max(1)));
    let start = tokio::time::Instant::now() + settings.ping_every;
    let mut ping = tokio::time::interval_at(start, settings.ping_every);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Wakes `silence_limit` after the last frame from the Worker (reset by each one), so a link
    // gone quiet is dropped on time, whatever the ping interval.
    let silence = tokio::time::sleep(settings.silence_limit);
    tokio::pin!(silence);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            frame = stream.next() => {
                let frame = match frame {
                    None => return LinkEnd::Dropped("the Worker closed the connection".into()),
                    Some(Err(e)) => return LinkEnd::Dropped(describe(&e)),
                    Some(Ok(frame)) => frame,
                };
                heard = Instant::now();
                silence.as_mut().reset(tokio::time::Instant::now() + settings.silence_limit);
                match frame {
                    Message::Text(text) => {
                        if let Frame::Rpc { id, message } = parse_frame(text.as_str()) {
                            let (server, out, permits) = (server.clone(), out.clone(), permits.clone());
                            tokio::spawn(async move {
                                let Ok(_turn) = permits.acquire_owned().await else { return };
                                if let Some(answer) = dispatch::answer(&server, &message).await {
                                    // The link may be gone by now; the answer goes with it.
                                    let _ = out.send(reply_frame(&id, answer)).await;
                                }
                            });
                        }
                    }
                    Message::Close(close) => {
                        return match close.map(|c| u16::from(c.code)) {
                            Some(REPLACED) => LinkEnd::Replaced,
                            Some(code) => LinkEnd::Dropped(format!("the Worker closed the link (code {code})")),
                            None => LinkEnd::Dropped("the Worker closed the link".into()),
                        };
                    }
                    // Binary frames are not part of the contract; WebSocket pings are answered
                    // by the library.
                    _ => {}
                }
            }
            Some(reply) = replies.recv() => {
                if let Err(e) = sink.send(Message::text(reply)).await {
                    return LinkEnd::Dropped(describe(&e));
                }
            }
            () = &mut silence => {
                return LinkEnd::Dropped(format!("nothing from the Worker for {:.1} s", heard.elapsed().as_secs_f64()));
            }
            _ = ping.tick() => {
                if let Err(e) = sink.send(Message::text(PING)).await {
                    return LinkEnd::Dropped(describe(&e));
                }
            }
            _ = next_change(changes) => {
                if matches!(config::load(config_path), Ok(Some(c)) if &c == current) {
                    continue;
                }
                let bye = CloseFrame { code: CloseCode::Normal, reason: "relay.json changed".into() };
                let _ = tokio::time::timeout(Duration::from_secs(2), sink.send(Message::Close(Some(bye)))).await;
                return LinkEnd::Changed;
            }
        }
    }
}

/// Opens the link: TLS with the Mozilla roots (plain only for a Worker on this PC, which
/// [`RelayConfig`] enforces), the secret as a bearer token, frames up to [`MAX_MESSAGE`].
pub async fn connect(config: &RelayConfig) -> Result<Link, String> {
    let mut request = config.connect_url().into_client_request().map_err(|e| describe(&e))?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", config.secret())).map_err(|_| "the relay secret is not a header value".to_string())?;
    auth.set_sensitive(true);
    request.headers_mut().insert(header::AUTHORIZATION, auth);
    request.headers_mut().insert(header::USER_AGENT, HeaderValue::from_static(concat!("prestissimo-relay/", env!("CARGO_PKG_VERSION"))));
    let ws = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
    let (link, _) = tokio_tungstenite::connect_async_tls_with_config(request, Some(ws), true, Some(Connector::Rustls(tls())))
        .await
        .map_err(|e| describe(&e))?;
    Ok(link)
}

/// A link error in words, never with a header (so never with the secret).
fn describe(e: &tungstenite::Error) -> String {
    match e {
        tungstenite::Error::Http(response) if response.status().as_u16() == 401 => {
            "the Worker refused the relay secret (HTTP 401): run `prestissimo connect claude-web` again".into()
        }
        tungstenite::Error::Http(response) => format!("the Worker answered HTTP {}", response.status().as_u16()),
        tungstenite::Error::HttpFormat(_) => "the link request could not be made".into(),
        other => other.to_string(),
    }
}

fn tls() -> Arc<rustls::ClientConfig> {
    static TLS: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    TLS.get_or_init(|| {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("the TLS provider offers TLS 1.2 and 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(config)
    })
    .clone()
}

// ---- admin calls (prestissimo connect claude-web --list / --revoke) ----

/// The Worker's admin endpoints (Bearer RELAY_SECRET).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admin {
    /// `GET /relay/status`: `{"linked": bool, "grants": number}`.
    Status,
    /// `POST /relay/revoke-all`: `{"revoked": number}`.
    RevokeAll,
}

/// Calls an admin endpoint and returns its answer, checked against the contract.
pub fn admin(config: &RelayConfig, what: Admin) -> Result<Value> {
    // No redirects: the answer comes from the Worker itself or not at all.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    let auth = format!("Bearer {}", config.secret());
    let host = config.host();
    let sent = match what {
        Admin::Status => agent.get(&config.endpoint("/relay/status")).header("Authorization", &auth).call(),
        Admin::RevokeAll => agent.post(&config.endpoint("/relay/revoke-all")).header("Authorization", &auth).send_empty(),
    };
    let mut response = sent.map_err(|e| anyhow!("could not reach the Worker at {host}: {e}"))?;
    match response.status().as_u16() {
        200 => {}
        401 => bail!("the Worker at {host} refused the relay secret (HTTP 401): run `prestissimo connect claude-web` again"),
        other => bail!("the Worker at {host} answered HTTP {other}"),
    }
    let body: Value = response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_json()
        .map_err(|_| anyhow!("the Worker at {host} gave an answer that is not JSON"))?;
    let number = |name: &str| body.get(name).and_then(Value::as_u64);
    match what {
        Admin::Status => match (body.get("linked").and_then(Value::as_bool), number("grants")) {
            (Some(linked), Some(grants)) => Ok(json!({ "linked": linked, "grants": grants })),
            _ => bail!("the Worker at {host} gave a status without \"linked\" and \"grants\""),
        },
        Admin::RevokeAll => match number("revoked") {
            Some(revoked) => Ok(json!({ "revoked": revoked })),
            None => bail!("the Worker at {host} gave an answer without \"revoked\""),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn the_backoff_doubles_from_one_second_to_a_minute_with_jitter_below_it() {
        let cap = Duration::from_secs(60);
        let steps: Vec<u64> = (0..10).map(|n| backoff(n, S, cap, 0.0).as_secs()).collect();
        assert_eq!(steps, [1, 2, 4, 8, 16, 32, 60, 60, 60, 60]);
        assert_eq!(backoff(u32::MAX, S, cap, 0.0), cap, "no overflow, however many attempts");
        for n in 0..12 {
            let base = backoff(n, S, cap, 0.0);
            let least = backoff(n, S, cap, 1.0);
            assert!(least <= base && least >= base.mul_f64(0.8), "step {n}: {least:?} against {base:?}");
            assert!(backoff(n, S, cap, f64::NAN) == base && backoff(n, S, cap, 7.0) == least, "jitter is clamped");
        }
        // Jitter spreads the waits.
        let waits: std::collections::HashSet<u128> = (0..50).map(|_| backoff(3, S, cap, jitter()).as_micros()).collect();
        assert!(waits.len() > 10, "{waits:?}");
        assert!((0..1000).map(|_| jitter()).all(|j| (0.0..1.0).contains(&j)));
    }

    #[test]
    fn frames_are_read_as_the_contract_says_and_anything_else_is_ignored() {
        assert_eq!(
            parse_frame(r#"{"type":"rpc","id":"a1","message":{"jsonrpc":"2.0","id":1,"method":"ping"}}"#),
            Frame::Rpc { id: "a1".into(), message: json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}) }
        );
        assert_eq!(parse_frame(r#"{"type":"pong"}"#), Frame::Pong);
        for other in [
            "",
            "not json",
            "[]",
            r#"{"type":"rpc","message":{}}"#,
            r#"{"type":"rpc","id":7,"message":{}}"#,
            r#"{"type":"rpc","id":"","message":{}}"#,
            r#"{"type":"rpc","id":"a"}"#,
            r#"{"type":"hello"}"#,
            r#"{"id":"a","message":{}}"#,
        ] {
            assert_eq!(parse_frame(other), Frame::Other, "{other}");
        }
        assert_eq!(parse_frame(&format!(r#"{{"type":"rpc","id":"{}","message":{{}}}}"#, "x".repeat(2000))), Frame::Other);
        let reply: Value = serde_json::from_str(&reply_frame("a\"1", json!({"jsonrpc": "2.0", "id": 1, "result": {}}))).unwrap();
        assert_eq!(reply, json!({"type": "rpc_result", "id": "a\"1", "message": {"jsonrpc": "2.0", "id": 1, "result": {}}}));
        assert_eq!(PING, json!({"type": "ping"}).to_string(), "the ping is the exact text the Worker auto-answers");
    }
}
