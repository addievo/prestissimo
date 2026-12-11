//! Apple Music over HTTP: tokens, catalogue lookups, the web player's stream source
//! (`webPlayback`) and its license endpoint. Tokens are never printed or logged.

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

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
}

/// `%APPDATA%\amtui` (settings, the user token) and `%LOCALAPPDATA%\amtui` (caches).
pub fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("amtui")
}
pub fn cache_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("amtui")
}

impl Client {
    /// Loads the user token, the developer token (cached until it expires) and the storefront.
    pub fn new() -> Result<Client> {
        let user = load_user_token().ok_or_else(|| {
            anyhow!(
                "no Apple Music user token: set AM_USER_TOKEN or put the media-user-token cookie in {}",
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
        let mut c = Client { http, dev, user, storefront: String::new() };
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

    pub fn api_get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let mut req = self.authed(self.http.get(&format!("{API}{path}")));
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        let mut resp = req.call().with_context(|| format!("GET {path}"))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().with_config().limit(64 << 20).read_to_string()?;
        if status != 200 {
            bail!("GET {path}: HTTP {status}: {}", clip(&body, 200));
        }
        Ok(serde_json::from_str(&body)?)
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

fn short(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

fn load_user_token() -> Option<String> {
    if let Some(t) = std::env::var("AM_USER_TOKEN").ok().filter(|t| !t.trim().is_empty()) {
        return Some(t.trim().to_string());
    }
    let t = std::fs::read_to_string(config_dir().join("user-token.txt")).ok()?;
    Some(t.trim().to_string()).filter(|t| !t.is_empty())
}

/// The web player's public developer token, cached in `%LOCALAPPDATA%\amtui` until a day
/// before it expires. `AM_DEV_TOKEN` overrides it.
fn dev_token(http: &ureq::Agent) -> Result<String> {
    if let Some(t) = std::env::var("AM_DEV_TOKEN").ok().filter(|t| !t.trim().is_empty()) {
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
    bail!("no developer token found in the web player bundle; set AM_DEV_TOKEN")
}
