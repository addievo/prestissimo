//! `%APPDATA%\prestissimo\relay.json`: where the user's relay Worker is and the secret that opens its
//! PC link. `prestissimo connect claude-web` writes it (readable only by the user, replaced atomically);
//! prestissimo-relay only reads it, and refuses one that other accounts can read.
//!
//! ```json
//! {
//!   "url": "https://prestissimo-relay-abcdef.you.workers.dev",
//!   "relay_secret": "<RELAY_SECRET: 32 random bytes, base64url without padding>",
//!   "approval_code": "<APPROVAL_CODE: 16 Crockford base32 characters>",
//!   "worker": "prestissimo-relay-abcdef"
//! }
//! ```
//!
//! `url` is the Worker's origin (no path). Plain `http://` is accepted for this PC only
//! (`localhost`, `127.0.0.1`, `[::1]`: `wrangler dev`), so the secret never crosses a network
//! unencrypted. Other fields are kept by `prestissimo connect` and ignored here.

use super::sys;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The file's name in `%APPDATA%\prestissimo`.
pub const FILE_NAME: &str = "relay.json";

/// relay.json is a few hundred bytes; anything far larger is not one.
const MAX_FILE: u64 = 64 * 1024;

/// What prestissimo-relay needs from relay.json.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayConfig {
    origin: String,
    secret: String,
    worker: Option<String>,
}

impl std::fmt::Debug for RelayConfig {
    // The secret never appears in a debug print (or a panic message built from one).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConfig").field("origin", &self.origin).field("worker", &self.worker).finish_non_exhaustive()
    }
}

impl RelayConfig {
    /// A config from its parts (tests and tools).
    pub fn new(url: &str, secret: &str) -> Result<RelayConfig> {
        Ok(RelayConfig { origin: origin_of(url)?, secret: secret_arg(secret)?, worker: None })
    }

    /// relay.json's text.
    pub fn parse(text: &str) -> Result<RelayConfig> {
        let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| anyhow!("relay.json is not valid JSON ({e})"))?;
        let field = |name: &str| v.get(name).and_then(Value::as_str);
        let url = field("url").ok_or_else(|| anyhow!("relay.json has no \"url\""))?;
        let secret = field("relay_secret").ok_or_else(|| anyhow!("relay.json has no \"relay_secret\""))?;
        let mut config = RelayConfig::new(url, secret)?;
        config.worker = field("worker").map(str::to_string);
        Ok(config)
    }

    /// The Worker's origin, such as `https://prestissimo-relay-abcdef.you.workers.dev`.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The Worker's host (and port), for logs: never the secret.
    pub fn host(&self) -> &str {
        self.origin.split_once("://").map_or(self.origin.as_str(), |(_, h)| h)
    }

    pub fn worker(&self) -> Option<&str> {
        self.worker.as_deref()
    }

    /// RELAY_SECRET.
    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// The PC link: `wss://<host>/relay/connect` (`ws://` for a Worker on this PC).
    pub fn connect_url(&self) -> String {
        let ws = if self.origin.starts_with("https://") { "wss" } else { "ws" };
        format!("{ws}://{}/relay/connect", self.host())
    }

    /// An endpoint of the Worker, such as `/relay/status`.
    pub fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    /// The connector URL claude.ai is given.
    pub fn mcp_url(&self) -> String {
        self.endpoint("/mcp")
    }
}

/// `https://host[:port]` from a URL with no path (a trailing slash is fine). `http://` only for
/// this PC.
pub fn origin_of(url: &str) -> Result<String> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").ok_or_else(|| anyhow!("relay.json's url is not a web address"))?;
    let scheme = scheme.to_ascii_lowercase();
    let host = rest.strip_suffix('/').unwrap_or(rest);
    if host.is_empty() || host.contains('/') {
        bail!("relay.json's url must be the Worker's address without a path, such as https://prestissimo-relay-abcdef.you.workers.dev");
    }
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')) {
        bail!("relay.json's url has characters a host name cannot have");
    }
    let host = host.to_ascii_lowercase();
    match scheme.as_str() {
        "https" => {}
        "http" if is_this_pc(&host) => {}
        "http" => bail!("relay.json's url must start with https:// (plain http is only for a Worker on this PC)"),
        _ => bail!("relay.json's url must start with https://"),
    }
    Ok(format!("{scheme}://{host}"))
}

/// Whether a host (with an optional port) is this PC.
fn is_this_pc(host_port: &str) -> bool {
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, port)) if port.is_empty() || port.starts_with(':') => return h == "::1",
            _ => return false,
        }
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1")
}

/// RELAY_SECRET as relay.json holds it: base64url (32 random bytes are 43 characters).
fn secret_arg(secret: &str) -> Result<String> {
    if !(32..=256).contains(&secret.len()) || !secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        bail!("relay.json's relay_secret is not a relay secret (run `prestissimo connect claude-web` again)");
    }
    Ok(secret.to_string())
}

/// The error for a relay.json that other accounts can read.
#[derive(Debug)]
pub struct NotPrivate(pub PathBuf);

impl std::fmt::Display for NotPrivate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} can be read by other accounts on this PC, so it is not used. Run `prestissimo connect claude-web` to write it again.",
            self.0.display()
        )
    }
}

impl std::error::Error for NotPrivate {}

/// `%APPDATA%\prestissimo\relay.json`.
pub fn default_path() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA").filter(|v| !v.is_empty()).ok_or_else(|| anyhow!("APPDATA is not set"))?;
    Ok(PathBuf::from(appdata).join("prestissimo").join(FILE_NAME))
}

/// Reads relay.json: Ok(None) when there is none. A file other accounts can read is refused
/// (whoever reads the secret can stand in for this PC), as is one that is not a relay config.
pub fn load(path: &Path) -> Result<Option<RelayConfig>> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!(e).context(format!("reading {}", path.display()))),
    };
    if !meta.is_file() || meta.len() > MAX_FILE {
        bail!("{} is not a relay config", path.display());
    }
    match sys::is_owner_only(path) {
        Ok(true) => {}
        Ok(false) => return Err(NotPrivate(path.to_path_buf()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!(e).context(format!("checking who can read {}", path.display()))),
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        // Removed since the check: as good as never there.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!(e).context(format!("reading {}", path.display()))),
    };
    RelayConfig::parse(&text).with_context(|| format!("in {}", path.display())).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    #[test]
    fn relay_json_as_am_connect_writes_it() {
        // The same text crates/tui/src/setup.rs writes (its test checks it parses there too).
        let text = format!(
            "{{\n  \"url\": \"https://prestissimo-relay-abcdef.jane.workers.dev\",\n  \"relay_secret\": \"{SECRET}\",\n  \
             \"approval_code\": \"ABCDEFGHJKMNPQRS\",\n  \"worker\": \"prestissimo-relay-abcdef\"\n}}\n"
        );
        let c = RelayConfig::parse(&text).unwrap();
        assert_eq!(c.origin(), "https://prestissimo-relay-abcdef.jane.workers.dev");
        assert_eq!(c.host(), "prestissimo-relay-abcdef.jane.workers.dev");
        assert_eq!(c.connect_url(), "wss://prestissimo-relay-abcdef.jane.workers.dev/relay/connect");
        assert_eq!(c.endpoint("/relay/status"), "https://prestissimo-relay-abcdef.jane.workers.dev/relay/status");
        assert_eq!(c.mcp_url(), "https://prestissimo-relay-abcdef.jane.workers.dev/mcp");
        assert_eq!(c.secret(), SECRET);
        assert_eq!(c.worker(), Some("prestissimo-relay-abcdef"));
        assert!(!format!("{c:?}").contains(SECRET), "the secret never shows in a debug print");
    }

    #[test]
    fn only_a_worker_address_is_taken() {
        assert_eq!(origin_of("https://X.workers.dev/").unwrap(), "https://x.workers.dev");
        assert_eq!(origin_of("http://127.0.0.1:8787").unwrap(), "http://127.0.0.1:8787");
        assert_eq!(origin_of("http://localhost:8787/").unwrap(), "http://localhost:8787");
        assert_eq!(origin_of("http://[::1]:8787").unwrap(), "http://[::1]:8787");
        assert_eq!(RelayConfig::new("http://127.0.0.1:9", SECRET).unwrap().connect_url(), "ws://127.0.0.1:9/relay/connect");
        for bad in [
            "http://prestissimo-relay.workers.dev",
            "http://127.0.0.1.evil.example",
            "http://[::2]:80",
            "ftp://x.workers.dev",
            "https://x.workers.dev/mcp",
            "https://user@x.workers.dev",
            "https://",
            "x.workers.dev",
            "https://x .workers.dev",
        ] {
            assert!(origin_of(bad).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn broken_configs_are_refused_without_showing_the_secret() {
        for text in [
            "not json".to_string(),
            "{}".to_string(),
            r#"{"url": "https://x.workers.dev"}"#.to_string(),
            format!(r#"{{"relay_secret": "{SECRET}"}}"#),
            r#"{"url": "https://x.workers.dev", "relay_secret": "short"}"#.to_string(),
            format!(r#"{{"url": "https://x.workers.dev", "relay_secret": "{SECRET} "}}"#),
            format!(r#"{{"url": "https://x.workers.dev", "relay_secret": "{SECRET}\n"}}"#),
        ] {
            let e = RelayConfig::parse(&text).unwrap_err();
            assert!(!format!("{e:#}").contains(SECRET), "{e:#}");
        }
        // A byte order mark (Notepad) is fine.
        assert!(RelayConfig::parse(&format!("\u{feff}{{\"url\": \"https://x.workers.dev\", \"relay_secret\": \"{SECRET}\"}}")).is_ok());
    }
}
