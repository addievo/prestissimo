//! A compact, lossless binary encoding of a song list, used for playlist tracks.
//!
//! Playlists are only ever read whole, so each one is stored as a single blob: reading a
//! 5,000-track playlist is then one row fetch and a linear decode instead of 5,000 row steps.
//!
//! Layout: format byte, varint count, then per song a varint flag set, the three required
//! strings (name, artist, album), varint `duration_ms`, and the optional fields that are
//! present, in field order. Strings are a varint byte length and UTF-8 bytes. Decoding checks
//! every bound and every string, so a damaged blob is an error, never a panic.

use anyhow::{bail, Context, Result};

use crate::Song;

const FORMAT: u8 = 1;

const CATALOG_ID: u32 = 1 << 0;
const LIBRARY_ID: u32 = 1 << 1;
const ALBUM_ARTIST: u32 = 1 << 2;
const TRACK_NUMBER: u32 = 1 << 3;
const DISC_NUMBER: u32 = 1 << 4;
const YEAR: u32 = 1 << 5;
const GENRE: u32 = 1 << 6;
const ARTWORK: u32 = 1 << 7;
const EXPLICIT: u32 = 1 << 8;
const DATE_ADDED: u32 = 1 << 9;
const KNOWN: u32 = (1 << 10) - 1;

/// Encodes `songs` into `out` (cleared first).
pub fn encode(songs: &[Song], out: &mut Vec<u8>) {
    out.clear();
    out.push(FORMAT);
    put_varint(out, songs.len() as u64);
    for s in songs {
        let mut flags = 0;
        flags |= flag(s.catalog_id.is_some(), CATALOG_ID);
        flags |= flag(s.library_id.is_some(), LIBRARY_ID);
        flags |= flag(s.album_artist.is_some(), ALBUM_ARTIST);
        flags |= flag(s.track_number.is_some(), TRACK_NUMBER);
        flags |= flag(s.disc_number.is_some(), DISC_NUMBER);
        flags |= flag(s.year.is_some(), YEAR);
        flags |= flag(s.genre.is_some(), GENRE);
        flags |= flag(s.artwork.is_some(), ARTWORK);
        flags |= flag(s.explicit, EXPLICIT);
        flags |= flag(s.date_added.is_some(), DATE_ADDED);
        put_varint(out, u64::from(flags));
        put_str(out, &s.name);
        put_str(out, &s.artist);
        put_str(out, &s.album);
        put_varint(out, u64::from(s.duration_ms));
        if let Some(v) = &s.catalog_id {
            put_str(out, v);
        }
        if let Some(v) = &s.library_id {
            put_str(out, v);
        }
        if let Some(v) = &s.album_artist {
            put_str(out, v);
        }
        if let Some(v) = s.track_number {
            put_varint(out, u64::from(v));
        }
        if let Some(v) = s.disc_number {
            put_varint(out, u64::from(v));
        }
        if let Some(v) = s.year {
            put_varint(out, u64::from(v));
        }
        if let Some(v) = &s.genre {
            put_str(out, v);
        }
        if let Some(v) = &s.artwork {
            put_str(out, v);
        }
        if let Some(v) = &s.date_added {
            put_str(out, v);
        }
    }
}

/// Decodes a blob written by [`encode`].
pub fn decode(blob: &[u8]) -> Result<Vec<Song>> {
    let mut r = Reader { buf: blob, pos: 0 };
    let format = r.byte().context("empty playlist blob")?;
    if format != FORMAT {
        bail!("unknown playlist blob format {format}");
    }
    let count = r.varint()?;
    // Every song takes at least 5 bytes, which bounds the allocation on a damaged count.
    if count > (blob.len() / 5) as u64 {
        bail!("playlist blob claims {count} songs in {} bytes", blob.len());
    }
    let mut songs = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let flags = r.u32()?;
        if flags & !KNOWN != 0 {
            bail!("unknown song flags {flags:#x} in playlist blob");
        }
        let name = r.string()?;
        let artist = r.string()?;
        let album = r.string()?;
        let duration_ms = r.u32()?;
        let catalog_id = r.opt_string(flags & CATALOG_ID != 0)?;
        let library_id = r.opt_string(flags & LIBRARY_ID != 0)?;
        let album_artist = r.opt_string(flags & ALBUM_ARTIST != 0)?;
        let track_number = r.opt_u32(flags & TRACK_NUMBER != 0)?;
        let disc_number = r.opt_u32(flags & DISC_NUMBER != 0)?;
        let year = match r.opt_u32(flags & YEAR != 0)? {
            Some(y) => Some(u16::try_from(y).context("year out of range in playlist blob")?),
            None => None,
        };
        let genre = r.opt_string(flags & GENRE != 0)?;
        let artwork = r.opt_string(flags & ARTWORK != 0)?;
        let date_added = r.opt_string(flags & DATE_ADDED != 0)?;
        songs.push(Song {
            catalog_id,
            library_id,
            name,
            artist,
            album,
            album_artist,
            duration_ms,
            track_number,
            disc_number,
            year,
            genre,
            artwork,
            explicit: flags & EXPLICIT != 0,
            date_added,
        });
    }
    if r.pos != blob.len() {
        bail!("{} trailing bytes in playlist blob", blob.len() - r.pos);
    }
    Ok(songs)
}

#[inline]
fn flag(on: bool, bit: u32) -> u32 {
    if on {
        bit
    } else {
        0
    }
}

#[inline]
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn put_str(out: &mut Vec<u8>, s: &str) {
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    #[inline]
    fn byte(&mut self) -> Result<u8> {
        let Some(&b) = self.buf.get(self.pos) else {
            bail!("playlist blob ends early");
        };
        self.pos += 1;
        Ok(b)
    }

    #[inline]
    fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                bail!("varint overflow in playlist blob");
            }
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                bail!("varint overflow in playlist blob");
            }
        }
    }

    #[inline]
    fn u32(&mut self) -> Result<u32> {
        let v = self.varint()?;
        u32::try_from(v).map_err(|_| anyhow::anyhow!("value {v} out of range in playlist blob"))
    }

    #[inline]
    fn string(&mut self) -> Result<String> {
        let len = self.varint()?;
        let end = usize::try_from(len)
            .ok()
            .and_then(|len| self.pos.checked_add(len))
            .filter(|&end| end <= self.buf.len());
        let Some(end) = end else {
            bail!("string runs past the end of the playlist blob");
        };
        let s = std::str::from_utf8(&self.buf[self.pos..end])
            .context("invalid UTF-8 in playlist blob")?
            .to_owned();
        self.pos = end;
        Ok(s)
    }

    #[inline]
    fn opt_string(&mut self, present: bool) -> Result<Option<String>> {
        if present {
            self.string().map(Some)
        } else {
            Ok(None)
        }
    }

    #[inline]
    fn opt_u32(&mut self, present: bool) -> Result<Option<u32>> {
        if present {
            self.u32().map(Some)
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn full() -> Song {
        Song {
            catalog_id: Some("1440857781".into()),
            library_id: Some("i.ABC".into()),
            name: "N\u{e4}me \u{6771}\u{4eac} \u{1F3B5}".into(),
            artist: "Artist".into(),
            album: String::new(),
            album_artist: Some("AA".into()),
            duration_ms: u32::MAX,
            track_number: Some(0),
            disc_number: Some(u32::MAX),
            year: Some(u16::MAX),
            genre: Some("G".into()),
            artwork: Some("https://x/{w}x{h}bb.jpg".into()),
            explicit: true,
            date_added: Some("2024-01-02T03:04:05Z".into()),
        }
    }

    #[test]
    fn round_trips_every_field_and_shape() {
        let songs = vec![full(), Song::default(), full(), Song { explicit: true, ..Song::default() }];
        let mut blob = Vec::new();
        encode(&songs, &mut blob);
        assert_eq!(decode(&blob).unwrap(), songs);
        encode(&[], &mut blob);
        assert_eq!(decode(&blob).unwrap(), Vec::<Song>::new());
    }

    #[test]
    fn damaged_blobs_are_errors_not_panics() {
        let mut blob = Vec::new();
        encode(&[full(), full()], &mut blob);
        assert!(decode(&[]).is_err());
        assert!(decode(&[9]).is_err());
        for cut in 1..blob.len() {
            assert!(decode(&blob[..cut]).is_err(), "truncated at {cut}");
        }
        let mut extra = blob.clone();
        extra.push(0);
        assert!(decode(&extra).is_err());
        // A huge claimed count must not allocate.
        let mut lie = vec![FORMAT];
        put_varint(&mut lie, u64::MAX >> 1);
        assert!(decode(&lie).is_err());
        // Flipping any byte never panics.
        for i in 0..blob.len() {
            let mut bad = blob.clone();
            bad[i] ^= 0xff;
            let _ = decode(&bad);
        }
    }

    #[test]
    fn largest_playlist_encodes_and_decodes_within_budget() {
        // 20,000 tracks, four times the biggest playlist the budgets name.
        let songs: Vec<Song> = (0..20_000)
            .map(|i| Song { name: format!("Song {i}"), library_id: Some(format!("i.{i:08X}")), ..full() })
            .collect();
        let mut blob = Vec::new();
        let t = Instant::now();
        encode(&songs, &mut blob);
        let decoded = decode(&blob).unwrap();
        let took = t.elapsed();
        assert_eq!(decoded, songs);
        assert!(took < Duration::from_millis(60), "encode+decode of 20,000 took {took:?}");
    }
}
