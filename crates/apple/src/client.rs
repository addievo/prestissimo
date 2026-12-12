//! Apple Music over HTTP: tokens, catalogue lookups, the web player's stream source
//! (`webPlayback`) and its license endpoint. Tokens are never printed or logged.

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const ORIGIN: &str = "https://music.apple.com";
const API: &str = "https://amp-api.music.apple.com";
const WEB_PLAYBACK: &str = "https://play.itunes.apple.com/WebObjects/MZPlay.woa/wa/webPlayback";
const LICENSE: &str =
    "https://play.itunes.apple.com/WebObjects/MZPlay.woa/wa/acquireWebPlaybackLicense";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

/// One stream flavor of a track from `webPlayback` (e.g. `28:ctrp256`) and its playlist URL.
#[derive(Clone, Debug)]
pub struct Asset {
    pub flavor: String,
    pub url: String,
}

#[derive(Clone)]
pub struct Client {
    http: ureq::Agent,
    dev: String,
    user: String,
    pub storefront: String,
    /// State every clone of this client shares (clones fetch pages on worker threads).
    pub(crate) shared: Arc<Shared>,
    /// Tests only: answers every API request in place of Apple (see [`Client::faked`]), so the
    /// network glue is tested on synthetic answers and nothing is ever sent.
    #[cfg(test)]
    pub(crate) fake: Option<Arc<FakeApi>>,
}

/// A made-up Apple Music for tests: `(method, path, query, body)` to `(status, body)`.
#[cfg(test)]
pub(crate) type FakeApi = dyn Fn(&str, &str, &[(&str, &str)], Option<&Value>) -> Result<(u16, String)> + Send + Sync;

/// Longest `Retry-After` honoured on HTTP 429, in seconds.
const MAX_RETRY_AFTER_SECS: u64 = 10;

/// What the clones of one [`Client`] learn about the API together.
#[derive(Debug)]
pub(crate) struct Shared {
    epoch: Instant,
    /// Milliseconds after `epoch` before which no request starts: set by a throttled (429)
    /// request so the other page workers back off with it instead of hammering the API.
    pause_until_ms: AtomicU64,
    /// Set once `syncedLyrics` answered 400: this storefront does not serve it.
    pub(crate) no_synced_lyrics: AtomicBool,
}

impl Shared {
    pub(crate) fn new() -> Shared {
        Shared { epoch: Instant::now(), pause_until_ms: AtomicU64::new(0), no_synced_lyrics: AtomicBool::new(false) }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Holds every request back for `wait` from now (a longer pause already set is kept).
    pub(crate) fn pause_for(&self, wait: Duration) {
        self.pause_until_ms.fetch_max(self.now_ms() + wait.as_millis() as u64, Ordering::Relaxed);
    }

    /// Sleeps until no pause is in force (returns at once when none is).
    pub(crate) fn wait_out_pause(&self) {
        loop {
            let (until, now) = (self.pause_until_ms.load(Ordering::Relaxed), self.now_ms());
            if until <= now {
                return;
            }
            std::thread::sleep(Duration::from_millis(until - now));
        }
    }
}

/// How long to wait before retry number `attempt` (1-based) of a request that answered
/// `status` (None: a transport error), or None to give up. 429 waits for `Retry-After`
/// (1 to 10 s) or backs off 1, 2, 4 s; 5xx and transport errors retry after 0.5 s and 1 s.
pub(crate) fn retry_wait(status: Option<u16>, attempt: u32, retry_after: Option<u64>) -> Option<Duration> {
    match status {
        Some(429) if attempt <= 3 => Some(match retry_after {
            Some(secs) => Duration::from_secs(secs.clamp(1, MAX_RETRY_AFTER_SECS)),
            None => Duration::from_secs(1 << (attempt - 1)),
        }),
        Some(s) if s < 500 => None,
        _ if attempt <= 2 => Some(Duration::from_millis(250 << attempt)),
        _ => None,
    }
}

/// A `Retry-After` header in seconds; the HTTP-date form is not used by Apple and is ignored.
pub(crate) fn parse_retry_after(v: &str) -> Option<u64> {
    v.trim().parse().ok()
}

/// `%APPDATA%\prestissimo` (settings, the user token) and `%LOCALAPPDATA%\prestissimo` (caches).
pub fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("prestissimo")
}
pub fn cache_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("prestissimo")
}

impl Client {
    /// Loads the user token, the developer token (cached until it expires) and the storefront.
    pub fn new() -> Result<Client> {
        let user = load_user_token().ok_or_else(|| {
            anyhow!(
                "no Apple Music user token: set PRESTISSIMO_USER_TOKEN or put the media-user-token cookie in {}",
                config_dir().join("user-token.txt").display()
            )
        })?;
        let http: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .user_agent(UA)
            .build()
            .into();
        let dev = dev_token(&http)?;
        let mut c = Client {
            http,
            dev,
            user,
            storefront: String::new(),
            shared: Arc::new(Shared::new()),
            #[cfg(test)]
            fake: None,
        };
        c.storefront = c.api_get("/v1/me/storefront", &[])?["data"][0]["id"]
            .as_str()
            .ok_or_else(|| anyhow!("no storefront"))?
            .to_string();
        Ok(c)
    }

    fn authed(&self, req: ureq::RequestBuilder<ureq::typestate::WithoutBody>) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        req.header("Authorization", &format!("Bearer {}", self.dev))
            .header("Media-User-Token", &self.user)
            .header("Origin", ORIGIN)
            .header("Referer", &format!("{ORIGIN}/"))
    }

    fn authed_post(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
        self.http
            .post(url)
            .header("Authorization", &format!("Bearer {}", self.dev))
            .header("Media-User-Token", &self.user)
            .header("X-Apple-Music-User-Token", &self.user)
            .header("Origin", ORIGIN)
            .header("Referer", &format!("{ORIGIN}/"))
    }

    /// One authenticated API request of any method (`GET`, `POST`, `PUT`, `DELETE`), with an
    /// optional JSON body: the status, the body and the `Retry-After` seconds, if any. Query
    /// parameters made only of URL-safe characters (ids, `filter[featured]`, comma lists) are
    /// sent as they are, the way the web player sends them; anything else is percent-encoded.
    /// No retries here (see `Client::request` in browse).
    pub(crate) fn api_call(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<(u16, String, Option<u64>)> {
        fn add_query<B>(mut req: ureq::RequestBuilder<B>, query: &[(&str, &str)]) -> ureq::RequestBuilder<B> {
            for (k, v) in query {
                req = if url_safe(k) && url_safe(v) { req.query_raw(*k, *v) } else { req.query(*k, *v) };
            }
            req
        }
        #[cfg(test)]
        if let Some(api) = &self.fake {
            return api(method, path, query, body).map(|(status, body)| (status, body, None));
        }
        let url = format!("{API}{path}");
        let sent = match method {
            "GET" => add_query(self.authed(self.http.get(&url)), query).call(),
            "DELETE" => add_query(self.authed(self.http.delete(&url)), query).call(),
            "POST" | "PUT" => {
                let req = if method == "POST" { self.http.post(&url) } else { self.http.put(&url) };
                let req = add_query(
                    req.header("Authorization", &format!("Bearer {}", self.dev))
                        .header("Media-User-Token", &self.user)
                        .header("Origin", ORIGIN)
                        .header("Referer", &format!("{ORIGIN}/")),
                    query,
                );
                match body {
                    Some(b) => req.send_json(b),
                    None => req.send_empty(),
                }
            }
            _ => bail!("unsupported HTTP method {method}"),
        };
        let mut resp = sent.with_context(|| format!("{method} {path}"))?;
        let status = resp.status().as_u16();
        let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(parse_retry_after);
        let body = resp.body_mut().with_config().limit(64 << 20).read_to_string()?;
        Ok((status, body, retry_after))
    }

    pub fn api_get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let (status, body) = self.api_body(path, query)?;
        if status != 200 {
            bail!("GET {path}: HTTP {status}: {}", clip(&body, 200));
        }
        Ok(serde_json::from_str(&body)?)
    }

    /// One authenticated GET of an API path: the status and the body, whatever the status.
    pub(crate) fn api_body(&self, path: &str, query: &[(&str, &str)]) -> Result<(u16, String)> {
        self.api_reply(path, query).map(|(status, body, _)| (status, body))
    }

    /// One authenticated GET: the status, the body and the `Retry-After` seconds, if any.
    fn api_reply(&self, path: &str, query: &[(&str, &str)]) -> Result<(u16, String, Option<u64>)> {
        #[cfg(test)]
        if let Some(api) = &self.fake {
            return api("GET", path, query, None).map(|(status, body)| (status, body, None));
        }
        let mut req = self.authed(self.http.get(&format!("{API}{path}")));
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        let mut resp = req.call().with_context(|| format!("GET {path}"))?;
        let status = resp.status().as_u16();
        let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(parse_retry_after);
        let body = resp.body_mut().with_config().limit(64 << 20).read_to_string()?;
        Ok((status, body, retry_after))
    }

    /// GET with retries (see [`retry_wait`]) on transport errors, 429 and 5xx. A 429 pauses
    /// every clone of this client, so concurrent page workers back off together.
    /// `Ok(None)` for 404 and 204 (nothing there); an error for any other non-200 status.
    pub(crate) fn api_text(&self, path: &str, query: &[(&str, &str)]) -> Result<Option<String>> {
        let mut attempt = 0u32;
        loop {
            self.shared.wait_out_pause();
            let r = self.api_reply(path, query);
            attempt += 1;
            let (status, retry_after) = match &r {
                Ok((s, _, ra)) => (Some(*s), *ra),
                Err(_) => (None, None),
            };
            let Some(wait) = retry_wait(status, attempt, retry_after) else {
                let (status, body, _) = r?;
                return match status {
                    200 => Ok(Some(body)),
                    204 | 404 => Ok(None),
                    _ => bail!("GET {path}: HTTP {status}: {}", clip(&body, 200)),
                };
            };
            if status == Some(429) {
                self.shared.pause_for(wait);
            } else {
                std::thread::sleep(wait);
            }
        }
    }

    /// The first catalogue song for a search term: (id, "Artist - Title").
    pub fn search_song(&self, term: &str) -> Result<(String, String)> {
        let v = self.api_get(
            &format!("/v1/catalog/{}/search", self.storefront),
            &[("term", term), ("types", "songs"), ("limit", "1")],
        )?;
        let s = &v["results"]["songs"]["data"][0];
        let id = s["id"].as_str().ok_or_else(|| anyhow!("no song found for {term:?}"))?;
        Ok((id.to_string(), label(&s["attributes"])))
    }

    pub fn song_label(&self, id: &str) -> Result<String> {
        let v = self.api_get(&format!("/v1/catalog/{}/songs/{id}", self.storefront), &[])?;
        Ok(label(&v["data"][0]["attributes"]))
    }

    /// The web player's stream source for a catalogue song.
    pub fn web_playback(&self, adam_id: &str) -> Result<Vec<Asset>> {
        let mut resp = self
            .authed_post(WEB_PLAYBACK)
            .send_json(&json!({ "salableAdamId": adam_id }))
            .context("webPlayback")?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string()?;
        let v: Value = serde_json::from_str(&text)
            .with_context(|| format!("webPlayback HTTP {status}: {}", clip(&text, 200)))?;
        let assets = v["songList"][0]["assets"].as_array().ok_or_else(|| {
            anyhow!("webPlayback HTTP {status}: no assets (failureType {}, {})", v["failureType"], v["customerMessage"])
        })?;
        Ok(assets
            .iter()
            .filter_map(|a| Some(Asset { flavor: a["flavor"].as_str()?.into(), url: a["URL"].as_str()?.into() }))
            .collect())
    }

    /// An authenticated JSON POST to one of Apple's playback URLs outside the API (the radio key
    /// server): the status and the body, whatever the status. The caller checks the URL is
    /// Apple's (the user's token goes with it). No retries: a license request is not repeated.
    pub(crate) fn post_json(&self, url: &str, body: &Value) -> Result<(u16, String)> {
        #[cfg(test)]
        if let Some(api) = &self.fake {
            return api("POST", url, &[], Some(body));
        }
        let mut resp = self.authed_post(url).send_json(body).with_context(|| format!("POST {}", short(url)))?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string()?;
        Ok((status, text))
    }

    /// Posts a PlayReady SOAP challenge (base64) for one key; returns the license bytes.
    pub fn license(&self, adam_id: &str, key_uri: &str, challenge_b64: &str) -> Result<Vec<u8>> {
        let mut resp = self
            .authed_post(LICENSE)
            .send_json(&json!({
                "challenge": challenge_b64,
                "key-system": "com.microsoft.playready",
                "uri": key_uri,
                "adamId": adam_id,
                "isLibrary": false,
                "user-initiated": true,
            }))
            .context("license request")?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().read_to_string()?;
        let v: Value = serde_json::from_str(&text)
            .with_context(|| format!("license HTTP {status}: {}", clip(&text, 200)))?;
        let lic = v["license"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
            anyhow!("license HTTP {status}: no license (status {}, errorCode {})", v["status"], v["errorCode"])
        })?;
        Ok(base64::engine::general_purpose::STANDARD.decode(lic)?)
    }

    pub fn get_text(&self, url: &str) -> Result<String> {
        let mut resp = self.http.get(url).call().with_context(|| format!("GET {}", short(url)))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().with_config().limit(16 << 20).read_to_string()?;
        if status != 200 {
            bail!("GET {}: HTTP {status}", short(url));
        }
        Ok(body)
    }

    /// The whole body of a URL (a radio stream's init segment, or one of its segments).
    pub fn get_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let mut resp = self.http.get(url).call().with_context(|| format!("GET {}", short(url)))?;
        let status = resp.status().as_u16();
        if status != 200 {
            bail!("GET {}: HTTP {status}", short(url));
        }
        Ok(resp.body_mut().with_config().limit(64 << 20).read_to_vec()?)
    }

    /// Bytes `start..=end` of a URL.
    pub fn get_range(&self, url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
        let mut resp = self
            .http
            .get(url)
            .header("Range", &format!("bytes={start}-{end}"))
            .call()
            .with_context(|| format!("GET {} [{start}-{end}]", short(url)))?;
        let status = resp.status().as_u16();
        if status != 206 && status != 200 {
            bail!("GET {} [{start}-{end}]: HTTP {status}", short(url));
        }
        let body = resp.body_mut().with_config().limit(64 << 20).read_to_vec()?;
        // A server that ignored the range sent the whole file: cut the slice out ourselves.
        if status == 200 {
            let (s, e) = (start as usize, (end as usize + 1).min(body.len()));
            return Ok(body.get(s..e).unwrap_or_default().to_vec());
        }
        Ok(body)
    }
}

fn label(a: &Value) -> String {
    format!("{} - {}", a["artistName"].as_str().unwrap_or("?"), a["name"].as_str().unwrap_or("?"))
}

pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect::<String>().replace('\n', " ")
}

/// Whether a query key or value can go into a URL as it is: letters, digits and `-._~,[]:`
/// (no `+`, which a server reads as a space, no `&`, `=`, `#`, `%` or spaces).
pub(crate) fn url_safe(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~,[]:".contains(&b))
}

fn short(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

/// Whether a user token is set up (`PRESTISSIMO_USER_TOKEN` or the saved file); says nothing about
/// whether Apple still accepts it.
pub fn has_user_token() -> bool {
    load_user_token().is_some()
}

fn load_user_token() -> Option<String> {
    if let Some(t) = std::env::var("PRESTISSIMO_USER_TOKEN").ok().filter(|t| !t.trim().is_empty()) {
        return Some(t.trim().to_string());
    }
    let t = std::fs::read_to_string(config_dir().join("user-token.txt")).ok()?;
    Some(t.trim().to_string()).filter(|t| !t.is_empty())
}

/// The web player's public developer token, cached in `%LOCALAPPDATA%\prestissimo` until a day
/// before it expires. `PRESTISSIMO_DEV_TOKEN` overrides it.
fn dev_token(http: &ureq::Agent) -> Result<String> {
    if let Some(t) = std::env::var("PRESTISSIMO_DEV_TOKEN").ok().filter(|t| !t.trim().is_empty()) {
        return Ok(t.trim().to_string());
    }
    let cache = cache_dir().join("dev-token.txt");
    if let Ok(t) = std::fs::read_to_string(&cache) {
        let t = t.trim().to_string();
        if expires_at(&t).is_some_and(|exp| exp > now_secs() + 86_400) {
            return Ok(t);
        }
    }
    let t = scrape_dev_token(http)?;
    let _ = std::fs::create_dir_all(cache_dir());
    let _ = std::fs::write(&cache, &t);
    Ok(t)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?).ok()
}

fn expires_at(jwt: &str) -> Option<u64> {
    claims(jwt)?["exp"].as_u64()
}

/// music.apple.com ships its developer token (issuer `AMPWebPlay`) in the main JS bundle.
fn scrape_dev_token(http: &ureq::Agent) -> Result<String> {
    let get = |url: &str| -> Result<String> {
        let mut r = http.get(url).call().with_context(|| format!("GET {url}"))?;
        Ok(r.body_mut().with_config().limit(32 << 20).read_to_string()?)
    };
    let html = get(&format!("{ORIGIN}/us/browse"))?;
    for (i, _) in html.match_indices("/assets/index") {
        let rest = &html[i..];
        let Some(end) = rest.find(".js") else { continue };
        let js = get(&format!("{ORIGIN}{}", &rest[..end + 3]))?;
        let mut from = 0;
        while let Some(p) = js[from..].find("eyJ") {
            let start = from + p;
            let tok: String = js[start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            from = start + tok.len().max(3);
            if tok.matches('.').count() == 2 && claims(&tok).is_some_and(|c| c["iss"] == "AMPWebPlay") {
                return Ok(tok);
            }
        }
    }
    bail!("no developer token found in the web player bundle; set PRESTISSIMO_DEV_TOKEN")
}

/// What Apple Music said about a user token (see [`Client::check_user_token`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenStatus {
    /// Apple accepted it. `storefront` is the account's storefront, for example `us`.
    Valid { storefront: String },
    /// Apple refused it (HTTP 401 or 403): the token is wrong or has expired.
    Refused { status: u16 },
}

impl Client {
    /// A client for an explicit user token, so `prestissimo setup` can check a token before saving it.
    /// The developer token comes from the same cache (or the web player) as in [`Client::new`];
    /// nothing is sent with the user token until [`Client::check_user_token`].
    pub fn with_user_token(user_token: &str) -> Result<Client> {
        let user = user_token.trim();
        if user.is_empty() {
            bail!("the Apple Music user token is empty");
        }
        let http: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .user_agent(UA)
            .build()
            .into();
        let dev = dev_token(&http)?;
        Ok(Client {
            http,
            dev,
            user: user.to_string(),
            storefront: String::new(),
            shared: Arc::new(Shared::new()),
            #[cfg(test)]
            fake: None,
        })
    }

    /// Tests only: a client for `storefront` whose every API request `api` answers (no token,
    /// no network).
    #[cfg(test)]
    pub(crate) fn faked(
        storefront: &str,
        api: impl Fn(&str, &str, &[(&str, &str)], Option<&Value>) -> Result<(u16, String)> + Send + Sync + 'static,
    ) -> Client {
        Client {
            http: ureq::Agent::config_builder().build().into(),
            dev: String::new(),
            user: String::new(),
            storefront: storefront.to_string(),
            shared: Arc::new(Shared::new()),
            fake: Some(Arc::new(api)),
        }
    }

    /// One cheap request (GET /v1/me/storefront, a few hundred bytes) that tells whether Apple
    /// accepts the user token. Network failures and unexpected answers are errors.
    pub fn check_user_token(&self) -> Result<TokenStatus> {
        let (status, body) = self.api_body("/v1/me/storefront", &[])?;
        token_status(status, &body)
    }
}

/// Reads the answer to GET /v1/me/storefront as a verdict on the user token.
pub(crate) fn token_status(status: u16, body: &str) -> Result<TokenStatus> {
    match status {
        200 => {
            let v: Value = serde_json::from_str(body).context("reading the storefront answer")?;
            let id = v["data"][0]["id"].as_str().filter(|s| !s.is_empty());
            let id = id.ok_or_else(|| anyhow!("Apple Music accepted the token but named no storefront"))?;
            Ok(TokenStatus::Valid { storefront: id.to_string() })
        }
        401 | 403 => Ok(TokenStatus::Refused { status }),
        _ => bail!("GET /v1/me/storefront: HTTP {status}: {}", clip(body, 200)),
    }
}

#[cfg(test)]
mod token_status_tests {
    use super::{token_status, TokenStatus};
    use std::time::Instant;

    #[test]
    fn a_storefront_answer_means_the_token_works() {
        let body = r#"{"data":[{"id":"au","type":"storefronts","attributes":{"name":"Australia"}}]}"#;
        assert_eq!(token_status(200, body).unwrap(), TokenStatus::Valid { storefront: "au".into() });
    }

    #[test]
    fn unauthorized_and_forbidden_mean_wrong_or_expired() {
        assert_eq!(token_status(401, "").unwrap(), TokenStatus::Refused { status: 401 });
        assert_eq!(token_status(403, "{\"errors\":[]}").unwrap(), TokenStatus::Refused { status: 403 });
    }

    #[test]
    fn other_answers_are_errors_not_verdicts() {
        assert!(token_status(500, "oops").is_err());
        assert!(token_status(429, "").is_err());
        assert!(token_status(200, "not json").is_err());
        assert!(token_status(200, r#"{"data":[]}"#).is_err());
        assert!(token_status(200, r#"{"data":[{"id":""}]}"#).is_err());
    }

    #[test]
    fn budget_a_64_mib_error_body_is_clipped_quickly() {
        // The largest body api_body reads (64 MiB): the error message stays short and fast.
        let body = "x".repeat(64 << 20);
        let t = Instant::now();
        let e = token_status(502, &body).unwrap_err().to_string();
        assert!(e.len() < 300, "{}", e.len());
        assert!(t.elapsed().as_millis() < 500, "{:?}", t.elapsed());
    }
}
