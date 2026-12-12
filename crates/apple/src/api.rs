//! The library, catalogue search, recently played and lyrics endpoints.
//!
//! Every method blocks on the network: call them off the UI thread.

use crate::client::Client;
use crate::models::{Album, LyricLine, Playlist, SearchResults, Song};
use crate::pages::collect_pages;
use crate::ttml::parse_ttml;
use crate::wire::{self, Page};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::fmt::Write as _;
use std::sync::atomic::Ordering;

/// Largest page the library endpoints accept.
const PAGE: usize = 100;
/// Largest `limit` the catalogue search accepts per type.
const SEARCH_MAX: u32 = 25;
/// Largest page of the recently played endpoint.
const RECENT_PAGE: u32 = 30;

/// Fills an artwork URL template: `{w}` and `{h}` become `size`, `{c}` (crop) `bb` and
/// `{f}` (format) `jpg`. Other text, including unknown `{...}`, is kept as is.
pub fn artwork_url(template: &str, size: u32) -> String {
    let mut out = String::with_capacity(template.len() + 8);
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if tail.starts_with("{w}") || tail.starts_with("{h}") {
            let _ = write!(out, "{size}");
        } else if tail.starts_with("{c}") {
            out.push_str("bb");
        } else if tail.starts_with("{f}") {
            out.push_str("jpg");
        } else {
            out.push('{');
            rest = &tail[1..];
            continue;
        }
        rest = &tail[3..];
    }
    out.push_str(rest);
    out
}

/// Ids go into URL paths: allow only what Apple ids contain (`i.xxx`, `p.xxx`, `pl.u-xxx`, digits),
/// and at least one letter or digit, so an id can never be a `.` or `..` path segment.
pub(crate) fn check_id(id: &str) -> Result<&str> {
    let allowed = id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if id.len() > 128 || !allowed || !id.bytes().any(|b| b.is_ascii_alphanumeric()) {
        bail!("invalid Apple Music id {:?}", crate::client::clip(id, 40));
    }
    Ok(id)
}

impl Client {
    /// One page of a paginated endpoint, `limit=100` at `offset`, with retries. 404 is empty.
    fn page<T>(&self, path: &str, extra: &[(&str, &str)], offset: usize, parse: fn(&str) -> Result<Page<T>>) -> Result<Page<T>> {
        let limit = PAGE.to_string();
        let off = offset.to_string();
        let mut q: Vec<(&str, &str)> = Vec::with_capacity(extra.len() + 2);
        q.push(("limit", &limit));
        if offset > 0 {
            q.push(("offset", &off));
        }
        q.extend_from_slice(extra);
        match self.api_text(path, &q)? {
            Some(body) => parse(&body).with_context(|| format!("GET {path} (offset {offset})")),
            None => Ok(Page::empty()),
        }
    }

    /// Every item of a paginated endpoint, in server order (see `collect_pages`). With
    /// `speculate`, the first few pages are requested together on the assumption that the
    /// endpoint honours `limit=100` and reports `meta.total` (the library collections do).
    pub(crate) fn all_pages<T: Send>(
        &self,
        path: &str,
        extra: &[(&str, &str)],
        parse: fn(&str) -> Result<Page<T>>,
        speculate: bool,
        progress: &mut dyn FnMut(usize, Option<usize>),
    ) -> Result<Vec<T>> {
        collect_pages(&|offset| self.page(path, extra, offset, parse), speculate.then_some(PAGE), progress)
    }

    /// Every song in the user's library, in library order. `progress(read, total)` is called on
    /// this thread after each page: `read` counts the library items read so far (music videos
    /// included, so it ends at `total`), `total` is known after the first page.
    pub fn library_songs(&self, progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<Vec<Song>> {
        self.all_pages("/v1/me/library/songs", &[], wire::songs_page, true, progress)
    }

    /// Every album in the user's library, with the catalogue album id when there is one.
    pub fn library_albums(&self) -> Result<Vec<Album>> {
        self.all_pages("/v1/me/library/albums", &[("relate", "catalog")], wire::albums_page, true, &mut |_, _| {})
    }

    /// Every playlist in the user's library.
    pub fn library_playlists(&self) -> Result<Vec<Playlist>> {
        // Usually a single page: requesting further pages up front would mostly be wasted.
        self.all_pages("/v1/me/library/playlists", &[], wire::playlists_page, false, &mut |_, _| {})
    }

    /// The tracks of a library playlist (`p.xxx`, preferred when both ids are known) or a
    /// catalogue playlist (`pl.xxx`). Music videos are skipped.
    pub fn playlist_tracks(&self, playlist: &Playlist) -> Result<Vec<Song>> {
        let path = match (&playlist.library_id, &playlist.catalog_id) {
            (Some(id), _) => format!("/v1/me/library/playlists/{}/tracks", check_id(id)?),
            (None, Some(id)) => format!("/v1/catalog/{}/playlists/{}/tracks", self.storefront, check_id(id)?),
            (None, None) => bail!("playlist {:?} has no id", playlist.name),
        };
        self.all_pages(&path, &[], wire::songs_page, false, &mut |_, _| {})
    }

    /// The tracks of a catalogue album (its catalogue id), in album order. Music videos are
    /// skipped; a song that cannot be played in this storefront has no `catalog_id`.
    pub fn album_tracks(&self, album_id: &str) -> Result<Vec<Song>> {
        let path = format!("/v1/catalog/{}/albums/{}/tracks", self.storefront, check_id(album_id)?);
        self.all_pages(&path, &[], wire::songs_page, false, &mut |_, _| {})
    }

    /// Catalogue search over songs, albums, artists and playlists; `limit` per type (1 to 25).
    pub fn search(&self, term: &str, limit: u32) -> Result<SearchResults> {
        let term = term.trim();
        if term.is_empty() {
            return Ok(SearchResults::default());
        }
        let limit = limit.clamp(1, SEARCH_MAX).to_string();
        let path = format!("/v1/catalog/{}/search", self.storefront);
        let q = [("term", term), ("types", "songs,albums,artists,playlists"), ("limit", limit.as_str())];
        match self.api_text(&path, &q)? {
            Some(body) => search_results(&body),
            None => Ok(SearchResults::default()),
        }
    }

    /// The most recently played tracks, newest first.
    pub fn recent_tracks(&self, limit: u32) -> Result<Vec<Song>> {
        let want = limit as usize;
        let mut out = Vec::with_capacity(want.min(1000));
        let mut offset = 0usize;
        while out.len() < want {
            let n = (want - out.len()).min(RECENT_PAGE as usize).to_string();
            let off = offset.to_string();
            let mut q = vec![("limit", n.as_str())];
            if offset > 0 {
                q.push(("offset", off.as_str()));
            }
            let Some(body) = self.api_text("/v1/me/recent/played/tracks", &q)? else { break };
            let page = wire::songs_page(&body).context("recently played")?;
            out.extend(page.items.into_iter().take(want - out.len()));
            match page.next {
                Some(n) if n > offset => offset = n,
                _ => break,
            }
        }
        Ok(out)
    }

    /// Lyrics of a catalogue song: time-synced lines when Apple has them, else plain lines
    /// (`start_ms` None), else an empty list.
    pub fn lyrics(&self, catalog_id: &str) -> Result<Vec<LyricLine>> {
        let id = check_id(catalog_id)?;
        let base = format!("/v1/catalog/{}/songs/{id}", self.storefront);
        // `/lyrics` already carries line timing (`itunes:timing="Line"`) when the song has it.
        let Some(body) = self.api_text(&format!("{base}/lyrics"), &[])? else { return Ok(Vec::new()) };
        let lines = lyrics_from_body(&body)?;
        let no_synced = &self.shared.no_synced_lyrics;
        if lines.is_empty() || lines.iter().any(|l| l.start_ms.is_some()) || no_synced.load(Ordering::Relaxed) {
            return Ok(lines);
        }
        // Plain lyrics: some storefronts serve timed lyrics only from `syncedLyrics`. Others
        // answer 400 there for every song; that is remembered (by every clone of this client)
        // so plain-lyrics songs cost one request. One attempt, no retries: the plain lines are
        // already in hand, and any failure keeps them.
        match self.api_body(&format!("{base}/syncedLyrics"), &[]) {
            Ok((200, body)) => {
                if let Ok(synced) = lyrics_from_body(&body) {
                    if synced.iter().any(|l| l.start_ms.is_some()) {
                        return Ok(synced);
                    }
                }
            }
            Ok((400, _)) => no_synced.store(true, Ordering::Relaxed),
            _ => {}
        }
        Ok(lines)
    }
}

/// Maps a search response; a type missing from the results is an empty list.
pub(crate) fn search_results(body: &str) -> Result<SearchResults> {
    let mut v: Value = serde_json::from_str(body).context("search: response is not JSON")?;
    let mut section = |name: &str| {
        v.get_mut("results").and_then(|r| r.get_mut(name)).and_then(|s| s.get_mut("data")).map(Value::take)
    };
    let songs = wire::items_from_value(section("songs")).into_iter().filter_map(wire::song).collect();
    let albums = wire::items_from_value(section("albums")).into_iter().filter_map(wire::album).collect();
    let artists = wire::items_from_value(section("artists")).into_iter().filter_map(wire::artist).collect();
    let playlists = wire::items_from_value(section("playlists")).into_iter().filter_map(wire::playlist).collect();
    Ok(SearchResults { songs, albums, artists, playlists })
}

/// The TTML of a lyrics response (`data[0].attributes.ttml`, or `ttmlLocalizations`), parsed.
pub(crate) fn lyrics_from_body(body: &str) -> Result<Vec<LyricLine>> {
    let v: Value = serde_json::from_str(body).context("lyrics: response is not JSON")?;
    let attrs = v.get("data").and_then(|d| d.get(0)).and_then(|d| d.get("attributes"));
    let ttml = attrs
        .and_then(|a| a.get("ttml").or_else(|| a.get("ttmlLocalizations")))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(parse_ttml(ttml))
}
