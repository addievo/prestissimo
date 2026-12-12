//! Apple Music radio past the algorithmic stations (RADIO track): how live stations and radio
//! show episodes are played, and radio shows as shelf items. See docs/radio.md for the facts.
//!
//! Live stations (Apple Music 1, Hits, Country, Chill...) and episodes are streams, not songs:
//! `webPlayback` refuses them (failureType 1010). The web player asks `GET /v1/play/assets` with
//! the station's `playParams` and `keyFormat=web`, and gets an HLS master playlist (fragmented MP4
//! AAC under `cbcs`, AES-CBC, with a PlayReady 4.3 header) and the key server, Apple's radio
//! license endpoint. The engine licenses the key there with `{challenge, uri, key-system}` plus
//! `event: beats1` for a live station, or the episode's id for an episode ([`license_body`]).
//!
//! Broadcasters (TuneIn and others: `streamingRadioSubType` `Shoutcast`, no DRM) answer with
//! their own `.pls` list of plain HTTP streams instead, which are not Apple's and are not played
//! here ([`BROADCASTER`]).
//!
//! Radio shows are `apple-curators` of kind `Show` ([`show`]); a show's page is an editorial
//! grouping (latest episodes, older ones by range, albums, playlists, similar shows). Episodes are
//! `stations` with `streamingRadioSubType` `Episode` ([`episode`]): a duration, played on their
//! own, seekable.
//!
//! No network in the mapping: every function takes a response body, so the tests run on
//! synthetic fixtures; the network glue is the few `Client` methods at the end.

use crate::api::check_id;
use crate::browse::{Page, Show};
use crate::client::clip;
use crate::shelves;
use crate::Client;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

/// Said for a broadcaster's station (TuneIn and others): a stream of their own, not Apple's.
pub const BROADCASTER: &str = "Broadcasters' own stations (TuneIn and others) cannot be played in Prestissimo: they are not Apple Music streams";

/// The key system the license request names (Windows' PlayReady).
const KEY_SYSTEM: &str = "com.microsoft.playready";

/// Where a live station's or an episode's audio comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RadioStream {
    pub station_id: String,
    /// The HLS master playlist (`https://...apple.com/...m3u8`).
    pub url: String,
    /// Apple's radio key server (an `https://...apple.com/` URL).
    pub key_server: String,
    /// A live broadcast (no end, no seeking) rather than an episode.
    pub live: bool,
}

// ---- small readers -----------------------------------------------------------------------------

/// A non-empty string, trimmed.
fn text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// `url` when it is an https URL on one of Apple's hosts (`apple.com` or a subdomain): the user's
/// token goes with requests to it, so nothing else is accepted.
pub(crate) fn apple_https(url: &str) -> Result<&str> {
    let rest = url.strip_prefix("https://").ok_or_else(|| anyhow!("not an https URL: {}", clip(url, 60)))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let ok_chars = !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let host = host.to_ascii_lowercase();
    if !ok_chars || !(host == "apple.com" || host.ends_with(".apple.com")) {
        bail!("not an Apple Music URL: {}", clip(url, 60));
    }
    Ok(url)
}

/// "2026-12-11T19:00:00Z" as "11 Dec 2026"; None when it is not a date.
fn short_date(iso: &str) -> Option<String> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let date = iso.get(..10)?;
    let mut parts = date.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if y.len() != 4 || !y.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let month = MONTHS.get(m.parse::<usize>().ok()?.checked_sub(1)?)?;
    let day: u32 = d.parse().ok().filter(|d| (1..=31).contains(d))?;
    Some(format!("{day} {month} {y}"))
}

// ---- shows and episodes as shelf items ---------------------------------------------------------

/// A radio show (`apple-curators` of kind `Show`) as an item: its host under its name. Curators
/// of other kinds (editors, labels) are not shows: None.
pub(crate) fn show(v: &Value) -> Option<Show> {
    if v.get("type").and_then(Value::as_str) != Some("apple-curators") {
        return None;
    }
    let a = v.get("attributes")?;
    if !a.get("kind").and_then(Value::as_str).is_some_and(|k| k.eq_ignore_ascii_case("show")) {
        return None;
    }
    let id = text(v.get("id")).filter(|id| check_id(id).is_ok())?;
    Some(Show {
        id,
        name: text(a.get("name")).unwrap_or_default(),
        subtitle: text(a.get("showHostName")).map(|h| shelves::plain_text(&h)).unwrap_or_default(),
        episode: false,
        artwork: text(a.pointer("/artwork/url")),
        duration_ms: None,
    })
}

/// A radio show episode (a `stations` resource with `streamingRadioSubType` `Episode`, or
/// `playParams.streamingKind` 1) as an item: the show's name under it (its editorial notes'
/// `standard`), else the day it aired; its length. Any other station: None.
pub(crate) fn episode(v: &Value) -> Option<Show> {
    if v.get("type").and_then(Value::as_str) != Some("stations") {
        return None;
    }
    let a = v.get("attributes")?;
    let subtype = a.get("streamingRadioSubType").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("episode"));
    let kind = a.pointer("/playParams/streamingKind").and_then(Value::as_u64) == Some(1);
    let on_air = a.get("isLive").and_then(Value::as_bool).unwrap_or(false);
    if !(subtype || kind) || on_air {
        return None;
    }
    let id = text(v.get("id")).filter(|id| check_id(id).is_ok())?;
    let notes = a.get("editorialNotes");
    let subtitle = [notes.and_then(|n| n.get("standard")), notes.and_then(|n| n.get("short"))]
        .into_iter()
        .find_map(text)
        .map(|s| shelves::plain_text(&s))
        .filter(|s| !s.is_empty())
        .or_else(|| a.pointer("/airTime/start").and_then(Value::as_str).and_then(short_date))
        .unwrap_or_default();
    Some(Show {
        id,
        name: text(a.get("name")).unwrap_or_default(),
        subtitle,
        episode: true,
        artwork: text(a.pointer("/artwork/url")),
        duration_ms: a.get("durationInMillis").and_then(Value::as_u64).filter(|ms| *ms > 0),
    })
}

/// Whether a station id is one the engine plays through the radio path (live stations and
/// episodes: `ra.` ids) rather than as a song.
pub fn is_radio_id(id: &str) -> bool {
    id.starts_with("ra.")
}

// ---- a show's page -------------------------------------------------------------------------------

/// What `/v1/catalog/{sf}/apple-curators/{id}` says about a show: its page's title (the name),
/// subtitle ("Hosted by" its host) and notes, without shelves yet, and the id of the editorial
/// grouping that holds its episodes. A curator that is not a show is an error.
pub(crate) fn show_header(body: &str) -> Result<(Page, Option<String>)> {
    let v: Value = serde_json::from_str(body).context("show: response is not JSON")?;
    let d = v.pointer("/data/0").filter(|d| d.is_object()).ok_or_else(|| anyhow!("no show in the answer"))?;
    let a = d.get("attributes").ok_or_else(|| anyhow!("no show in the answer"))?;
    if a.get("kind").and_then(Value::as_str).is_some_and(|k| !k.eq_ignore_ascii_case("show")) {
        bail!("this is not a radio show");
    }
    let host = text(a.get("showHostName")).map(|h| shelves::plain_text(&h)).filter(|h| !h.is_empty());
    let notes = a.get("editorialNotes");
    let notes = [notes.and_then(|n| n.get("standard")), notes.and_then(|n| n.get("short"))]
        .into_iter()
        .find_map(text)
        .map(|s| shelves::plain_text(&s))
        .unwrap_or_default();
    let grouping = d
        .pointer("/relationships/grouping/data")
        .and_then(Value::as_array)
        .and_then(|g| g.iter().find_map(|g| text(g.get("id"))))
        .filter(|id| check_id(id).is_ok());
    let page = Page {
        title: text(a.get("name")).unwrap_or_default(),
        subtitle: host.map(|h| format!("Hosted by {h}")).unwrap_or_default(),
        notes,
        shelves: Vec::new(),
    };
    Ok((page, grouping))
}

// ---- playing: the stream and its license -------------------------------------------------------

/// The query of `GET /v1/play/assets` for a station answer (`/v1/catalog/{sf}/stations/{id}`):
/// its `playParams` as they are (strings, numbers, booleans) and `keyFormat=web`, and whether it
/// is a live broadcast. Only streams of Apple's own play here: a broadcaster says so
/// ([`BROADCASTER`]), and an algorithmic station (songs, `format` `tracks`) is not a stream.
pub(crate) fn assets_query(station_body: &str) -> Result<(Vec<(String, String)>, bool)> {
    let v: Value = serde_json::from_str(station_body).context("station: response is not JSON")?;
    let a = v.pointer("/data/0/attributes").ok_or_else(|| anyhow!("no station in the answer"))?;
    let params = a.get("playParams").and_then(Value::as_object).ok_or_else(|| anyhow!("the station has no play parameters"))?;
    let format = params.get("format").and_then(Value::as_str).unwrap_or("");
    if format != "stream" {
        bail!("this station plays songs, not a stream");
    }
    let subtype = a.get("streamingRadioSubType").and_then(Value::as_str).unwrap_or("");
    let broadcaster = subtype.eq_ignore_ascii_case("shoutcast")
        || params.get("streamingKind").and_then(Value::as_u64) == Some(2)
        || params.get("hasDrm").and_then(Value::as_bool) == Some(false);
    if broadcaster {
        bail!(BROADCASTER);
    }
    let mut query = Vec::with_capacity(params.len() + 1);
    for (k, v) in params {
        let value = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        query.push((k.clone(), value));
    }
    query.push(("keyFormat".into(), "web".into()));
    let live = a.get("isLive").and_then(Value::as_bool).unwrap_or(false);
    Ok((query, live))
}

/// The stream in a `/v1/play/assets` answer: its first asset's playlist and key server, both
/// Apple's https URLs. A playlist that is not HLS (a broadcaster's `.pls`) says so.
pub(crate) fn stream_of(station_id: &str, live: bool, assets_body: &str) -> Result<RadioStream> {
    let v: Value = serde_json::from_str(assets_body).context("play assets: response is not JSON")?;
    let asset = v.pointer("/results/assets/0").ok_or_else(|| anyhow!("Apple Music sent no stream for this station"))?;
    let url = text(asset.get("url")).ok_or_else(|| anyhow!("Apple Music sent no stream for this station"))?;
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    if path.ends_with(".pls") || path.ends_with(".m3u") {
        bail!(BROADCASTER);
    }
    let url = apple_https(&url)?.to_string();
    let key_server = text(asset.get("keyServerUrl")).ok_or_else(|| anyhow!("Apple Music sent no key server for this stream"))?;
    let key_server = apple_https(&key_server)?.to_string();
    Ok(RadioStream { station_id: station_id.to_string(), url, key_server, live })
}

/// The JSON the radio key server takes, as the web player sends it: the base64 challenge, the
/// key's URI (the PlayReady `EXT-X-KEY` data URI), the key system, and `event: beats1` for a live
/// station or the episode's id (not a library item, asked for by the user) for an episode.
pub(crate) fn license_body(stream: &RadioStream, key_uri: &str, challenge_b64: &str) -> Value {
    let mut body = json!({ "challenge": challenge_b64, "uri": key_uri, "key-system": KEY_SYSTEM });
    if stream.live {
        body["event"] = json!("beats1");
    } else {
        body["adamId"] = json!(stream.station_id);
        body["isLibrary"] = json!(false);
        body["user-initiated"] = json!(true);
    }
    body
}

/// The license in the key server's answer: `license` (base64) where `status` is 0, flat or inside
/// `streaming-response.streaming-keys[0]` or `license-responses[0]`. Apple's error statuses read
/// plainly (-1004: too many devices, -1017: not in this country).
pub(crate) fn license_of(status: u16, body: &str) -> Result<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let v: Value = serde_json::from_str(body).with_context(|| format!("radio license HTTP {status}: {}", clip(body, 200)))?;
    let r = v
        .pointer("/streaming-response/streaming-keys/0")
        .or_else(|| v.pointer("/license-responses/0"))
        .unwrap_or(&v);
    let code = r.get("errorCode").or_else(|| r.get("status")).and_then(Value::as_i64);
    match code {
        Some(-1004) => bail!("Apple Music is playing on too many devices right now"),
        Some(-1017) => bail!("this station is not available in your country"),
        Some(c) if c != 0 => bail!("radio license HTTP {status}: Apple Music refused it (status {c})"),
        _ => {}
    }
    if !(200..300).contains(&status) {
        bail!("radio license HTTP {status}: {}", clip(body, 200));
    }
    let lic = r.get("license").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("radio license HTTP {status}: no license"))?;
    STANDARD.decode(lic.trim()).map_err(|_| anyhow!("radio license: the license is not base64"))
}

// ---- network glue ------------------------------------------------------------------------------

/// The account's storefront, checked before it goes into a path.
fn storefront(c: &Client) -> Result<&str> {
    let sf = c.storefront.as_str();
    if sf.is_empty() || !sf.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("no Apple Music storefront is known for this account");
    }
    Ok(sf)
}

impl Client {
    /// Where a live station's or an episode's audio comes from: the station's play parameters,
    /// then `GET /v1/play/assets` with them (both read-only).
    pub fn radio_stream(&self, station_id: &str) -> Result<RadioStream> {
        let id = check_id(station_id)?;
        let station = self
            .get_opt(&format!("/v1/catalog/{}/stations/{id}", storefront(self)?), &[])?
            .ok_or_else(|| anyhow!("Apple Music has no such station"))?;
        let (query, live) = assets_query(&station)?;
        let q: Vec<(&str, &str)> = query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let assets = self.get_opt("/v1/play/assets", &q)?.ok_or_else(|| anyhow!("Apple Music sent no stream for this station"))?;
        stream_of(id, live, &assets)
    }

    /// Licenses a radio stream's key: posts the PlayReady challenge (base64) for the key `key_uri`
    /// names to the stream's key server; the license bytes.
    pub fn radio_license(&self, stream: &RadioStream, key_uri: &str, challenge_b64: &str) -> Result<Vec<u8>> {
        let url = apple_https(&stream.key_server)?;
        let (status, body) = self.post_json(url, &license_body(stream, key_uri, challenge_b64))?;
        license_of(status, &body)
    }

    /// A radio show's page: its name, host and notes, and the shelves of its editorial grouping
    /// (latest episodes, older ones by range, albums, playlists, similar shows).
    pub fn show_page(&self, show_id: &str) -> Result<Page> {
        let id = check_id(show_id)?;
        let sf = storefront(self)?;
        let body = self
            .get_opt(&format!("/v1/catalog/{sf}/apple-curators/{id}"), &[])?
            .ok_or_else(|| anyhow!("Apple Music has no such radio show"))?;
        let (mut page, grouping) = show_header(&body)?;
        if let Some(g) = grouping {
            if let Some(body) = self.get_opt(&format!("/v1/editorial/{sf}/groupings/{g}"), &[("platform", "web")])? {
                page.shelves = shelves::editorial_shelves(&body)?;
            }
        }
        Ok(page)
    }
}
