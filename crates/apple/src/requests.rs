//! The requests behind browsing and library edits, built by pure functions so tests can check
//! exactly what would be sent (method, path, query, body) without sending anything, and the one
//! place that sends them ([`Client::request`]).
//!
//! The write endpoints (ratings, library add and delete, playlist edits) change the user's own
//! library: they are only ever sent by the app on the user's command, never by tests.

use crate::api::check_id;
use crate::browse::{Item, Rating};
use crate::client::{clip, retry_wait, Client};
use crate::models::Song;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Post,
    Put,
    Delete,
}

impl Method {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        }
    }
}

/// One API request: method, path under `https://amp-api.music.apple.com`, query and JSON body.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Request {
    pub method: Method,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
}

impl Request {
    fn new(method: Method, path: String) -> Request {
        Request { method, path, query: Vec::new(), body: None }
    }

    pub(crate) fn get(path: &str, query: &[(&str, &str)]) -> Request {
        let query = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Request { method: Method::Get, path: path.to_string(), query, body: None }
    }
}

/// The catalogue id of an item if it has one, else its library id, with the matching resource
/// type (`songs` or `library-songs`, ...). Artists have no rating; stations have only one id.
fn rated(item: &Item) -> Result<(&'static str, &str)> {
    fn pick<'a>(cat: &'a Option<String>, lib: &'a Option<String>, c: &'static str, l: &'static str) -> Result<(&'static str, &'a str)> {
        match (cat.as_deref(), lib.as_deref()) {
            (Some(id), _) => Ok((c, id)),
            (None, Some(id)) => Ok((l, id)),
            (None, None) => bail!("it has no Apple Music id"),
        }
    }
    match item {
        Item::Song(s) => pick(&s.catalog_id, &s.library_id, "songs", "library-songs"),
        Item::Album(a) => pick(&a.catalog_id, &a.library_id, "albums", "library-albums"),
        Item::Playlist(p) => pick(&p.catalog_id, &p.library_id, "playlists", "library-playlists"),
        Item::Station(s) => Ok(("stations", s.id.as_str())),
        Item::Artist(_) | Item::Category(_) | Item::Show(_) => bail!("only songs, albums, playlists and stations can be rated"),
    }
}

/// Favourite (`value` 1) or Suggest Less (`value` -1): `PUT /v1/me/ratings/{type}/{id}` with a
/// rating resource; no rating: `DELETE` of the same path.
pub(crate) fn rate_request(item: &Item, rating: Rating) -> Result<Request> {
    let (kind, id) = rated(item)?;
    let path = format!("/v1/me/ratings/{kind}/{}", check_id(id)?);
    let value = match rating {
        Rating::Love => 1,
        Rating::Dislike => -1,
        Rating::None => return Ok(Request::new(Method::Delete, path)),
    };
    let mut r = Request::new(Method::Put, path);
    r.body = Some(json!({ "type": "rating", "attributes": { "value": value } }));
    Ok(r)
}

/// `POST /v1/me/library?ids[songs]=...` (or `ids[albums]`, `ids[playlists]`) for a catalogue
/// item. A song or playlist already in the library is refused (it would be added twice); an
/// album in the library is not (adding it fills in its missing songs).
pub(crate) fn add_to_library_request(item: &Item) -> Result<Request> {
    let (kind, id, in_library) = match item {
        Item::Song(s) => ("songs", s.catalog_id.as_deref(), s.library_id.is_some()),
        Item::Album(a) => ("albums", a.catalog_id.as_deref(), false),
        Item::Playlist(p) => ("playlists", p.catalog_id.as_deref(), p.library_id.is_some()),
        Item::Artist(_) | Item::Station(_) | Item::Category(_) | Item::Show(_) => bail!("only songs, albums and playlists can be added to the library"),
    };
    if in_library {
        bail!("it is already in your library");
    }
    let id = check_id(id.ok_or_else(|| anyhow!("it is not in the Apple Music catalogue, so it cannot be added"))?)?;
    let mut r = Request::new(Method::Post, "/v1/me/library".into());
    r.query.push((format!("ids[{kind}]"), id.to_string()));
    Ok(r)
}

/// `DELETE /v1/me/library/{songs|albums|playlists}/{library id}`.
pub(crate) fn delete_from_library_request(item: &Item) -> Result<Request> {
    let (kind, id) = match item {
        Item::Song(s) => ("songs", s.library_id.as_deref()),
        Item::Album(a) => ("albums", a.library_id.as_deref()),
        Item::Playlist(p) => ("playlists", p.library_id.as_deref()),
        Item::Artist(_) | Item::Station(_) | Item::Category(_) | Item::Show(_) => bail!("only songs, albums and playlists can be deleted from the library"),
    };
    let id = check_id(id.ok_or_else(|| anyhow!("it is not in your library"))?)?;
    Ok(Request::new(Method::Delete, format!("/v1/me/library/{kind}/{id}")))
}

/// The track references for a playlist body: a song's library id (`library-songs`) when it has
/// one, else its catalogue id (`songs`); songs with neither (or a malformed id) are left out.
fn track_refs(songs: &[Song]) -> Vec<Value> {
    songs
        .iter()
        .filter_map(|s| match (s.library_id.as_deref().filter(|i| check_id(i).is_ok()), s.catalog_id.as_deref().filter(|i| check_id(i).is_ok())) {
            (Some(id), _) => Some(json!({ "id": id, "type": "library-songs" })),
            (None, Some(id)) => Some(json!({ "id": id, "type": "songs" })),
            (None, None) => None,
        })
        .collect()
}

/// `POST /v1/me/library/playlists/{p.id}/tracks` with `{"data":[{"id","type"}...]}`. Only the
/// user's own library playlists (`p.` ids) take new songs.
pub(crate) fn add_to_playlist_request(playlist_library_id: &str, songs: &[Song]) -> Result<Request> {
    let id = check_id(playlist_library_id)?;
    if !id.starts_with("p.") {
        bail!("only your own library playlists can take new songs");
    }
    let data = track_refs(songs);
    if data.is_empty() {
        bail!("none of these songs has an Apple Music id to add");
    }
    let mut r = Request::new(Method::Post, format!("/v1/me/library/playlists/{id}/tracks"));
    r.body = Some(json!({ "data": data }));
    Ok(r)
}

/// `POST /v1/me/library/playlists` with the name, the description (left out when empty) and the
/// songs (left out when there are none).
pub(crate) fn create_playlist_request(name: &str, description: &str, songs: &[Song]) -> Result<Request> {
    let name = name.trim();
    if name.is_empty() {
        bail!("a playlist needs a name");
    }
    let mut attributes = json!({ "name": name });
    if !description.trim().is_empty() {
        attributes["description"] = json!(description.trim());
    }
    let mut body = json!({ "attributes": attributes });
    let tracks = track_refs(songs);
    if !tracks.is_empty() {
        body["relationships"] = json!({ "tracks": { "data": tracks } });
    }
    let mut r = Request::new(Method::Post, "/v1/me/library/playlists".into());
    r.body = Some(body);
    Ok(r)
}

/// `POST /v1/me/stations/next-tracks/{id}?limit=N`: the next songs of an algorithmic station.
pub(crate) fn next_tracks_request(station_id: &str, limit: u32) -> Result<Request> {
    let mut r = Request::new(Method::Post, format!("/v1/me/stations/next-tracks/{}", check_id(station_id)?));
    r.query.push(("limit".into(), limit.clamp(1, 100).to_string()));
    Ok(r)
}

/// Reads the answer to a write: 200 to 204 is done; clearing a rating that is not there (404)
/// is done too; 401 and 403 are a refusal; anything else an error with Apple's message.
pub(crate) fn check_write(req: &Request, status: u16, body: &str) -> Result<()> {
    match status {
        200..=204 => Ok(()),
        404 if req.method == Method::Delete && req.path.starts_with("/v1/me/ratings/") => Ok(()),
        401 | 403 => bail!("Apple Music refused it (HTTP {status}); sign in again if this keeps happening"),
        _ => bail!("{} {}: HTTP {status}: {}", req.method.as_str(), req.path, clip(body, 200)),
    }
}

impl Client {
    /// Sends a request: the status and body, whatever the status. Throttling (429) is waited out
    /// (every clone of this client backs off together) and retried; a GET, PUT or DELETE is also
    /// retried after a transport error or a 5xx, a POST never is (it may have been done).
    pub(crate) fn request(&self, req: &Request) -> Result<(u16, String)> {
        let query: Vec<(&str, &str)> = req.query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let repeatable = req.method != Method::Post;
        let mut attempt = 0u32;
        loop {
            self.shared.wait_out_pause();
            let r = self.api_call(req.method.as_str(), &req.path, &query, req.body.as_ref());
            attempt += 1;
            let (status, retry_after) = match &r {
                Ok((s, _, ra)) => (Some(*s), *ra),
                Err(_) => (None, None),
            };
            let wait = if repeatable || status == Some(429) { retry_wait(status, attempt, retry_after) } else { None };
            let Some(wait) = wait else {
                let (status, body, _) = r?;
                return Ok((status, body));
            };
            if status == Some(429) {
                self.shared.pause_for(wait);
            } else {
                std::thread::sleep(wait);
            }
        }
    }

    /// A GET with retries: the body on 200, None on 204 and 404 (nothing there), an error on
    /// any other status.
    pub(crate) fn get_opt(&self, path: &str, query: &[(&str, &str)]) -> Result<Option<String>> {
        let (status, body) = self.request(&Request::get(path, query))?;
        match status {
            200 => Ok(Some(body)),
            204 | 404 => Ok(None),
            _ => bail!("GET {path}: HTTP {status}: {}", clip(&body, 200)),
        }
    }

    /// Sends a write and reads its answer (see [`check_write`]); the body on success.
    pub(crate) fn write(&self, req: &Request) -> Result<String> {
        let (status, body) = self.request(req)?;
        check_write(req, status, &body)?;
        Ok(body)
    }
}
