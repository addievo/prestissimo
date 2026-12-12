//! Library pins (RADIO track, with the web app's Library): the few library items the user pinned
//! to the top of their library, read with `GET /v1/me/library/pins`, and Pin and Unpin.
//!
//! As the web app does it: pins are library items (songs, albums, playlists, artists) named by
//! their library id; `POST /v1/me/library/pins/{id}` pins one, `DELETE` of the same path unpins
//! it, and a pin past Apple's limit (six) is refused with HTTP 400. Pin and Unpin change the
//! user's own library: they are built by pure functions and tested as requests, never sent by
//! tests, and only ever sent by the app on the user's command.

use crate::api::check_id;
use crate::browse::Item;
use crate::client::clip;
use crate::requests::{Method, Request};
use crate::shelves;
use crate::Client;
use anyhow::{anyhow, bail, Result};

/// The most pins Apple keeps, and so the page size the web app reads them with.
pub const MAX_PINS: usize = 6;

/// The library id a pin is made under: a library song's, album's, playlist's or artist's; None
/// for what is not in the library (and for stations, categories and shows, which cannot be
/// pinned).
pub fn pin_id(item: &Item) -> Option<&str> {
    let id = match item {
        Item::Song(s) => s.library_id.as_deref(),
        Item::Album(a) => a.library_id.as_deref(),
        Item::Playlist(p) => p.library_id.as_deref(),
        Item::Artist(a) => a.library_id.as_deref(),
        Item::Station(_) | Item::Category(_) | Item::Show(_) => None,
    };
    id.filter(|id| check_id(id).is_ok())
}

/// `GET /v1/me/library/pins` as the web app asks it: the pins' meta, at most [`MAX_PINS`], a
/// pinned song's album, playlist and artist, a pinned artist's catalogue entry.
pub(crate) fn pins_request() -> Request {
    let limit = MAX_PINS.to_string();
    Request::get(
        "/v1/me/library/pins",
        &[
            ("meta", "libraryPin"),
            ("limit", limit.as_str()),
            ("include[library-songs]", "albums,playlists,artists"),
            ("include[library-artists]", "catalog"),
            ("fields[artists]", "artwork"),
        ],
    )
}

fn pin_path(item: &Item) -> Result<String> {
    let id = pin_id(item).ok_or_else(|| match item {
        Item::Station(_) | Item::Category(_) | Item::Show(_) => anyhow!("only songs, albums, playlists and artists can be pinned"),
        _ => anyhow!("only what is in your library can be pinned"),
    })?;
    Ok(format!("/v1/me/library/pins/{id}"))
}

/// Pin: `POST /v1/me/library/pins/{library id}`, no body.
pub(crate) fn pin_request(item: &Item) -> Result<Request> {
    Ok(Request { method: Method::Post, path: pin_path(item)?, query: Vec::new(), body: None })
}

/// Unpin: `DELETE /v1/me/library/pins/{library id}`.
pub(crate) fn unpin_request(item: &Item) -> Result<Request> {
    Ok(Request { method: Method::Delete, path: pin_path(item)?, query: Vec::new(), body: None })
}

/// Reads the answer to Pin or Unpin: 200 to 204 is done (and so is unpinning what is not pinned,
/// 404); a pin refused with 400 is one too many; 401 and 403 are a refusal.
pub(crate) fn check_pin(req: &Request, status: u16, body: &str) -> Result<()> {
    match status {
        200..=204 => Ok(()),
        404 if req.method == Method::Delete => Ok(()),
        400 if req.method == Method::Post => bail!("Apple Music keeps at most {MAX_PINS} pins: unpin one first"),
        401 | 403 => bail!("Apple Music refused it (HTTP {status}); sign in again if this keeps happening"),
        _ => bail!("{} {}: HTTP {status}: {}", req.method.as_str(), req.path, clip(body, 200)),
    }
}

/// The pinned items of a pins answer, in Apple's order (kinds prestissimo cannot show skipped).
pub(crate) fn pins(body: &str) -> Result<Vec<Item>> {
    Ok(shelves::items_page(body)?.items)
}

impl Client {
    /// The library's pins, in order (none when Apple has none for this account).
    pub fn library_pins(&self) -> Result<Vec<Item>> {
        let req = pins_request();
        let query: Vec<(&str, &str)> = req.query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        match self.get_opt(&req.path, &query)? {
            Some(body) => pins(&body),
            None => Ok(Vec::new()),
        }
    }

    /// Pins a library item.
    pub fn pin(&self, item: &Item) -> Result<()> {
        let req = pin_request(item)?;
        let (status, body) = self.request(&req)?;
        check_pin(&req, status, &body)
    }

    /// Unpins a library item.
    pub fn unpin(&self, item: &Item) -> Result<()> {
        let req = unpin_request(item)?;
        let (status, body) = self.request(&req)?;
        check_pin(&req, status, &body)
    }
}
