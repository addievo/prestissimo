//! The shapes the rest of prestissimo works with. Field meanings are fixed: other crates build on them.

use serde::{Deserialize, Serialize};

/// A song, from the catalogue or the user's library.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Song {
    /// Catalogue id, the one playback uses (`salableAdamId`). None when the track is not playable
    /// from the catalogue (an upload, or not available in this storefront).
    pub catalog_id: Option<String>,
    /// Library id (`i.xxxx`) when the song is in the user's library.
    pub library_id: Option<String>,
    pub name: String,
    pub artist: String,
    pub album: String,
    pub album_artist: Option<String>,
    pub duration_ms: u32,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub year: Option<u16>,
    pub genre: Option<String>,
    /// Artwork URL template with `{w}` and `{h}` placeholders.
    pub artwork: Option<String>,
    pub explicit: bool,
    /// ISO 8601, when added to the library.
    pub date_added: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Album {
    pub catalog_id: Option<String>,
    pub library_id: Option<String>,
    pub name: String,
    pub artist: String,
    pub year: Option<u16>,
    pub track_count: Option<u32>,
    pub artwork: Option<String>,
    pub date_added: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Artist {
    pub catalog_id: Option<String>,
    pub library_id: Option<String>,
    pub name: String,
    pub artwork: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    /// `p.xxxx` for library playlists.
    pub library_id: Option<String>,
    /// `pl.xxxx` for catalogue (editorial or shared) playlists.
    pub catalog_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub curator: Option<String>,
    pub artwork: Option<String>,
    pub track_count: Option<u32>,
    pub last_modified: Option<String>,
    pub can_edit: bool,
}

/// One line of lyrics; `start_ms` is None for unsynced lyrics.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LyricLine {
    pub start_ms: Option<u32>,
    pub end_ms: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchResults {
    pub songs: Vec<Song>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
}
