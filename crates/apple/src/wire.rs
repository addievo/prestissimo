//! The Apple Music JSON wire format and its one-pass mapping to [`crate::models`].
//!
//! Pages deserialize straight into typed structs (no intermediate `serde_json::Value` tree),
//! skipping every attribute we do not use. Scalars are lenient (a number where a string was
//! expected, a null, a float duration) so one odd record never costs a whole page. If a page
//! still fails the typed parse, it is re-read item by item and only the bad items are dropped.

use crate::models::{Album, Artist, Playlist, Song};
use anyhow::{Context, Result};
use serde::de::{DeserializeOwned, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::fmt;

/// One page of a paginated response, already mapped.
#[derive(Debug)]
pub(crate) struct Page<T> {
    pub items: Vec<T>,
    /// How many resources the page held before mapping, counting the skipped ones (music
    /// videos, unparseable items). Only `raw == 0` means the page itself was empty.
    pub raw: usize,
    /// The `offset` of the next page, from the response's `next` link.
    pub next: Option<usize>,
    /// `meta.total`, when the endpoint reports it.
    pub total: Option<usize>,
}

impl<T> Page<T> {
    pub fn empty() -> Page<T> {
        Page { items: Vec::new(), raw: 0, next: None, total: None }
    }
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Kind {
    #[serde(rename = "songs")]
    Song,
    #[serde(rename = "library-songs")]
    LibrarySong,
    #[serde(rename = "albums")]
    Album,
    #[serde(rename = "library-albums")]
    LibraryAlbum,
    #[serde(rename = "artists")]
    Artist,
    #[serde(rename = "library-artists")]
    LibraryArtist,
    #[serde(rename = "playlists")]
    Playlist,
    #[serde(rename = "library-playlists")]
    LibraryPlaylist,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub(crate) struct Res<A> {
    #[serde(default, deserialize_with = "lenient_str")]
    id: Option<String>,
    #[serde(rename = "type", default)]
    kind: Kind,
    // Missing Options are None without `default`, which would demand `A: Default`.
    attributes: Option<A>,
    relationships: Option<Rels>,
}

#[derive(Deserialize, Default)]
struct Rels {
    #[serde(default)]
    catalog: Option<RelData>,
}

#[derive(Deserialize, Default)]
struct RelData {
    #[serde(default)]
    data: Vec<RelItem>,
}

#[derive(Deserialize, Default)]
struct RelItem {
    #[serde(default, deserialize_with = "lenient_str")]
    id: Option<String>,
}

#[derive(Deserialize)]
struct WirePage<A> {
    #[serde(default = "Vec::new")]
    data: Vec<Res<A>>,
    #[serde(default, deserialize_with = "next_offset")]
    next: Option<usize>,
    #[serde(default)]
    meta: Option<Meta>,
}

#[derive(Deserialize, Default)]
struct Meta {
    #[serde(default, deserialize_with = "lenient_u32")]
    total: Option<u32>,
}

#[derive(Deserialize, Default)]
struct Artwork {
    #[serde(default, deserialize_with = "lenient_str")]
    url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct PlayParams {
    #[serde(deserialize_with = "lenient_str")]
    catalog_id: Option<String>,
    /// `pl.xxxx` of a library playlist that is shared or was added from the catalogue.
    #[serde(deserialize_with = "lenient_str")]
    global_id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct SongAttrs {
    #[serde(deserialize_with = "lenient_str")]
    name: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    artist_name: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    album_name: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    album_artist_name: Option<String>,
    #[serde(deserialize_with = "lenient_u32")]
    duration_in_millis: Option<u32>,
    #[serde(deserialize_with = "lenient_u32")]
    track_number: Option<u32>,
    #[serde(deserialize_with = "lenient_u32")]
    disc_number: Option<u32>,
    #[serde(rename = "releaseDate", deserialize_with = "year_of")]
    year: Option<u16>,
    #[serde(rename = "genreNames", deserialize_with = "first_str")]
    genre: Option<String>,
    artwork: Option<Artwork>,
    #[serde(rename = "contentRating", deserialize_with = "is_explicit")]
    explicit: bool,
    #[serde(deserialize_with = "lenient_str")]
    date_added: Option<String>,
    play_params: Option<PlayParams>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct AlbumAttrs {
    #[serde(deserialize_with = "lenient_str")]
    name: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    artist_name: Option<String>,
    #[serde(rename = "releaseDate", deserialize_with = "year_of")]
    year: Option<u16>,
    #[serde(deserialize_with = "lenient_u32")]
    track_count: Option<u32>,
    artwork: Option<Artwork>,
    #[serde(deserialize_with = "lenient_str")]
    date_added: Option<String>,
    play_params: Option<PlayParams>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct ArtistAttrs {
    #[serde(deserialize_with = "lenient_str")]
    name: Option<String>,
    artwork: Option<Artwork>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Description {
    #[serde(deserialize_with = "lenient_str")]
    standard: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    short: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct PlaylistAttrs {
    #[serde(deserialize_with = "lenient_str")]
    name: Option<String>,
    description: Option<Description>,
    #[serde(deserialize_with = "lenient_str")]
    curator_name: Option<String>,
    artwork: Option<Artwork>,
    #[serde(deserialize_with = "lenient_u32")]
    track_count: Option<u32>,
    #[serde(deserialize_with = "lenient_str")]
    last_modified_date: Option<String>,
    #[serde(deserialize_with = "lenient_bool")]
    can_edit: Option<bool>,
    play_params: Option<PlayParams>,
}

// ---- mapping -----------------------------------------------------------------------------------

fn nonempty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
}

fn art(a: Option<Artwork>) -> Option<String> {
    nonempty(a.and_then(|a| a.url))
}

/// Songs and library songs; anything else (music videos, stations) is skipped.
///
/// `catalog_id` is set only for songs playable from the catalogue: a catalogue song carries
/// `playParams` only when it can be played with a subscription in this storefront, and a
/// library song plays through `playParams.catalogId`. `reportingId` is not a fallback: live
/// libraries never carry it without `catalogId`, and it differs from `catalogId` on some songs.
pub(crate) fn song(r: Res<SongAttrs>) -> Option<Song> {
    let a = r.attributes.unwrap_or_default();
    let id = nonempty(r.id);
    let (catalog_id, library_id) = match r.kind {
        Kind::Song => (id.filter(|_| a.play_params.is_some()), None),
        // Uploads and tracks missing from this storefront have no `catalogId`: not playable.
        Kind::LibrarySong => (a.play_params.and_then(|p| nonempty(p.catalog_id)), id),
        _ => return None,
    };
    Some(Song {
        catalog_id,
        library_id,
        name: a.name.unwrap_or_default(),
        artist: a.artist_name.unwrap_or_default(),
        album: a.album_name.unwrap_or_default(),
        album_artist: nonempty(a.album_artist_name),
        duration_ms: a.duration_in_millis.unwrap_or(0),
        track_number: a.track_number.filter(|n| *n > 0),
        disc_number: a.disc_number.filter(|n| *n > 0),
        year: a.year,
        genre: a.genre,
        artwork: art(a.artwork),
        explicit: a.explicit,
        date_added: nonempty(a.date_added),
    })
}

pub(crate) fn album(r: Res<AlbumAttrs>) -> Option<Album> {
    let a = r.attributes.unwrap_or_default();
    let id = nonempty(r.id);
    let (catalog_id, library_id) = match r.kind {
        Kind::Album => (id, None),
        Kind::LibraryAlbum => {
            // `relate=catalog` puts the catalogue album's id in relationships.catalog.data[0].
            let rel = r
                .relationships
                .and_then(|r| r.catalog)
                .and_then(|c| c.data.into_iter().next())
                .and_then(|i| nonempty(i.id));
            (rel.or_else(|| a.play_params.and_then(|p| nonempty(p.catalog_id))), id)
        }
        _ => return None,
    };
    Some(Album {
        catalog_id,
        library_id,
        name: a.name.unwrap_or_default(),
        artist: a.artist_name.unwrap_or_default(),
        year: a.year,
        track_count: a.track_count,
        artwork: art(a.artwork),
        date_added: nonempty(a.date_added),
    })
}

pub(crate) fn artist(r: Res<ArtistAttrs>) -> Option<Artist> {
    let a = r.attributes.unwrap_or_default();
    let id = nonempty(r.id);
    let (catalog_id, library_id) = match r.kind {
        Kind::Artist => (id, None),
        // `relate=catalog` puts the catalogue artist's id in relationships.catalog.data[0].
        Kind::LibraryArtist => (
            r.relationships.and_then(|r| r.catalog).and_then(|c| c.data.into_iter().next()).and_then(|i| nonempty(i.id)),
            id,
        ),
        _ => return None,
    };
    Some(Artist { catalog_id, library_id, name: a.name.unwrap_or_default(), artwork: art(a.artwork) })
}

pub(crate) fn playlist(r: Res<PlaylistAttrs>) -> Option<Playlist> {
    let a = r.attributes.unwrap_or_default();
    let id = nonempty(r.id);
    let (catalog_id, library_id, can_edit) = match r.kind {
        Kind::Playlist => (id, None, false),
        Kind::LibraryPlaylist => (
            a.play_params.and_then(|p| nonempty(p.global_id)),
            id,
            a.can_edit.unwrap_or(false),
        ),
        _ => return None,
    };
    let description = a.description.and_then(|d| nonempty(d.standard).or(nonempty(d.short)));
    Some(Playlist {
        library_id,
        catalog_id,
        name: a.name.unwrap_or_default(),
        description,
        curator: nonempty(a.curator_name),
        artwork: art(a.artwork),
        track_count: a.track_count,
        last_modified: nonempty(a.last_modified_date),
        can_edit,
    })
}

// ---- pages -------------------------------------------------------------------------------------

/// Parses one page: typed fast path, item-by-item fallback when the page does not fit the types.
pub(crate) fn parse_page<A: DeserializeOwned, T>(body: &str, map: fn(Res<A>) -> Option<T>) -> Result<Page<T>> {
    let (raw, data, next, total) = match serde_json::from_str::<WirePage<A>>(body) {
        Ok(p) => (p.data.len(), p.data, p.next, p.meta.and_then(|m| m.total)),
        Err(_) => {
            let mut v: Value = serde_json::from_str(body).context("response is not JSON")?;
            let next = v.get("next").and_then(Value::as_str).and_then(offset_param);
            let total = v.get("meta").and_then(|m| m.get("total")).and_then(Value::as_u64).map(|t| t.min(u32::MAX as u64) as u32);
            let data = v.get_mut("data").map(Value::take);
            let raw = data.as_ref().and_then(Value::as_array).map_or(0, Vec::len);
            (raw, items_from_value(data), next, total)
        }
    };
    let mut items = Vec::with_capacity(data.len());
    items.extend(data.into_iter().filter_map(map));
    Ok(Page { items, raw, next, total: total.map(|t| t as usize) })
}

/// Deserializes each element of a JSON array on its own, dropping the ones that do not fit.
pub(crate) fn items_from_value<A: DeserializeOwned>(data: Option<Value>) -> Vec<Res<A>> {
    match data {
        Some(Value::Array(items)) => items.into_iter().filter_map(|i| serde_json::from_value(i).ok()).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn songs_page(body: &str) -> Result<Page<Song>> {
    parse_page(body, song)
}
pub(crate) fn albums_page(body: &str) -> Result<Page<Album>> {
    parse_page(body, album)
}
pub(crate) fn playlists_page(body: &str) -> Result<Page<Playlist>> {
    parse_page(body, playlist)
}
pub(crate) fn artists_page(body: &str) -> Result<Page<Artist>> {
    parse_page(body, artist)
}

/// The `offset` query parameter of a `next` link such as `/v1/me/library/songs?offset=100`.
pub(crate) fn offset_param(next: &str) -> Option<usize> {
    let query = next.split_once('?')?.1;
    query.split('&').find_map(|kv| kv.strip_prefix("offset=")).and_then(|v| v.parse().ok())
}

// ---- lenient scalar deserializers ---------------------------------------------------------------

fn drain_seq<'de, S: SeqAccess<'de>>(mut s: S) -> Result<(), S::Error> {
    while s.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, M: MapAccess<'de>>(mut m: M) -> Result<(), M::Error> {
    while m.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

/// Implements the visitor methods every lenient deserializer shares: anything not handled
/// explicitly (null, the wrong scalar, an array, an object) becomes the fallback value.
macro_rules! lenient_rest {
    ($fallback:expr) => {
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok($fallback)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok($fallback)
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }
        fn visit_seq<S: SeqAccess<'de>>(self, s: S) -> Result<Self::Value, S::Error> {
            drain_seq(s).map(|_| $fallback)
        }
        fn visit_map<M: MapAccess<'de>>(self, m: M) -> Result<Self::Value, M::Error> {
            drain_map(m).map(|_| $fallback)
        }
    };
}

/// A string; numbers become their decimal text (ids are sometimes numeric); anything else None.
fn lenient_str<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a string")
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }
        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        lenient_rest!(None);
    }
    d.deserialize_any(V)
}

struct LenientStr(Option<String>);
impl<'de> Deserialize<'de> for LenientStr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        lenient_str(d).map(LenientStr)
    }
}

/// A non-negative integer that fits u32; integral floats and numeric strings are accepted.
fn lenient_u32<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<u32>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a number")
        }
        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(u32::try_from(v).ok())
        }
        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(u32::try_from(v).ok())
        }
        fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
            Ok((v.is_finite() && v >= 0.0 && v <= u32::MAX as f64).then(|| v.round() as u32))
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(v.trim().parse().ok())
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        lenient_rest!(None);
    }
    d.deserialize_any(V)
}

fn lenient_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<bool>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a bool")
        }
        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }
        lenient_rest!(None);
    }
    d.deserialize_any(V)
}

/// The first non-empty string of an array (`genreNames`), without allocating the rest.
fn first_str<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an array of strings")
        }
        fn visit_seq<S: SeqAccess<'de>>(self, mut s: S) -> Result<Self::Value, S::Error> {
            let mut first = None;
            while first.is_none() {
                match s.next_element::<LenientStr>()? {
                    Some(LenientStr(v)) => first = nonempty(v),
                    None => return Ok(None),
                }
            }
            drain_seq(s)?;
            Ok(first)
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()).filter(|s| !s.is_empty()))
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }
        fn visit_map<M: MapAccess<'de>>(self, m: M) -> Result<Self::Value, M::Error> {
            drain_map(m).map(|_| None)
        }
    }
    d.deserialize_any(V)
}

/// The year of an ISO date (`"2019-05-17"`, `"2019"`), read without allocating.
fn year_of<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<u16>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a date")
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(year_prefix(v))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok((1000..=9999).contains(&v).then_some(v as u16))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok((1000..=9999).contains(&v).then_some(v as u16))
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        lenient_rest!(None);
    }
    d.deserialize_any(V)
}

pub(crate) fn year_prefix(v: &str) -> Option<u16> {
    let b = v.as_bytes();
    if b.len() < 4 || !b[..4].iter().all(u8::is_ascii_digit) || b.get(4).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let y = b[..4].iter().fold(0u16, |acc, d| acc * 10 + (d - b'0') as u16);
    (y > 0).then_some(y)
}

/// `contentRating == "explicit"`.
fn is_explicit<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a content rating")
        }
        fn visit_str<E>(self, v: &str) -> Result<bool, E> {
            Ok(v.eq_ignore_ascii_case("explicit"))
        }
        fn visit_u64<E>(self, _: u64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_i64<E>(self, _: i64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_f64<E>(self, _: f64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_bool<E>(self, _: bool) -> Result<bool, E> {
            Ok(false)
        }
        lenient_rest!(false);
    }
    d.deserialize_any(V)
}

/// The `offset` of a `next` link, read without keeping the link.
fn next_offset<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Option<usize>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a next link")
        }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(offset_param(v))
        }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        lenient_rest!(None);
    }
    d.deserialize_any(V)
}
