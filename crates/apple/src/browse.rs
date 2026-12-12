//! The browsing side of Apple Music for parity with the web app: Home, New, Radio and charts as
//! pages of shelves, artist and album pages, library lists that live outside the synced mirror
//! (Recently Added, Artists, Made for You), stations, ratings and library edits.
//!
//! CONTRACT (v0.2.0 parity batch): the types and signatures here are fixed for the builders; the
//! DATA track fills in the bodies (each `bail!`s until then), the UI and ACTIONS tracks build
//! against these types with fakes.

use crate::{Album, Artist, Client, Playlist, Song};
use anyhow::{bail, Result};

/// A radio station: live (Apple Music 1 and friends) or algorithmic (a personal, artist, genre or
/// mood station, which plays as a stream of ordinary songs from [`Client::station_next_tracks`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Station {
    pub id: String,
    pub name: String,
    /// A line under the name: the curator, "Live", the station's description.
    pub subtitle: String,
    /// A live broadcast (not a stream of songs).
    pub live: bool,
    pub artwork: Option<String>,
}

/// One thing on a shelf.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Song(Song),
    Album(Album),
    Playlist(Playlist),
    Artist(Artist),
    Station(Station),
}

/// A titled row of items ("Recently Played", "Top Songs", "Similar Artists").
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shelf {
    pub title: String,
    pub items: Vec<Item>,
}

/// A screen of shelves: Home, New, Radio, Charts, an artist, the extras under an album.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub title: String,
    /// A line under the title (an artist's genre, an album's artist and year).
    pub subtitle: String,
    /// Editorial notes, plain text (an album's or artist's description); may be empty.
    pub notes: String,
    pub shelves: Vec<Shelf>,
}

/// A song's rating: Favourite (love), Suggest Less (dislike) or none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rating {
    Love,
    Dislike,
    #[default]
    None,
}

/// Who made a song: a role ("Producer", "Composer") and the people credited with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credit {
    pub role: String,
    pub names: Vec<String>,
}

/// The public link for an item on music.apple.com (Share and Copy Link), for `storefront`;
/// None for items without a catalogue id (library-only songs and uploaded files).
pub fn share_url(item: &Item, storefront: &str) -> Option<String> {
    let _ = (item, storefront);
    None
}

impl Client {
    /// Home: the personal recommendation shelves the web app shows (Top Picks, Recently Played,
    /// Made for You, Stations for You, More Like, New Releases for You, mood, genre and decade
    /// shelves, Replay), in Apple's order.
    pub fn home_page(&self) -> Result<Page> {
        bail!("home_page is not built yet")
    }

    /// New: the editorial shelves (new this week, trending, charts, DJ mixes, coming soon...).
    pub fn new_page(&self) -> Result<Page> {
        bail!("new_page is not built yet")
    }

    /// Radio: live stations, Stations for You (the personal station first), genre and mood
    /// stations.
    pub fn radio_page(&self) -> Result<Page> {
        bail!("radio_page is not built yet")
    }

    /// Charts: top songs, albums and playlists, and the daily and city chart playlists.
    pub fn charts_page(&self) -> Result<Page> {
        bail!("charts_page is not built yet")
    }

    /// An artist's page from their catalogue id: latest release, top songs, essential albums,
    /// albums, singles and EPs, playlists, compilations, appears on, similar artists.
    pub fn artist_page(&self, artist_id: &str) -> Result<Page> {
        let _ = artist_id;
        bail!("artist_page is not built yet")
    }

    /// A catalogue album: the album, its tracks in order, and a page of the extras under it
    /// (notes, other versions, more by the artist, featured on, you might also like).
    pub fn album_page(&self, album_id: &str) -> Result<(Album, Vec<Song>, Page)> {
        let _ = album_id;
        bail!("album_page is not built yet")
    }

    /// A catalogue (editorial or shared) playlist's tracks, in order.
    pub fn catalog_playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Song>> {
        let _ = playlist_id;
        bail!("catalog_playlist_tracks is not built yet")
    }

    /// Library: what was added most recently (albums and playlists), newest first.
    pub fn library_recently_added(&self, limit: usize) -> Result<Vec<Item>> {
        let _ = limit;
        bail!("library_recently_added is not built yet")
    }

    /// Library: every artist, sorted by name.
    pub fn library_artists(&self) -> Result<Vec<Artist>> {
        bail!("library_artists is not built yet")
    }

    /// Library: the Made for You playlists (personal mixes, Replay).
    pub fn made_for_you(&self) -> Result<Vec<Playlist>> {
        bail!("made_for_you is not built yet")
    }

    /// The station for a song, an artist or an album (Create Station); None when Apple has none.
    pub fn station_for(&self, item: &Item) -> Result<Option<Station>> {
        let _ = item;
        bail!("station_for is not built yet")
    }

    /// The next songs of an algorithmic station (call again for more). A live station has none.
    pub fn station_next_tracks(&self, station_id: &str) -> Result<Vec<Song>> {
        let _ = station_id;
        bail!("station_next_tracks is not built yet")
    }

    /// A song's rating.
    pub fn song_rating(&self, song_id: &str) -> Result<Rating> {
        let _ = song_id;
        bail!("song_rating is not built yet")
    }

    /// Rates an item (a song, album or playlist): Favourite, Suggest Less, or clears it.
    pub fn rate(&self, item: &Item, rating: Rating) -> Result<()> {
        let _ = (item, rating);
        bail!("rate is not built yet")
    }

    /// Adds a catalogue song, album or playlist to the library.
    pub fn add_to_library(&self, item: &Item) -> Result<()> {
        let _ = item;
        bail!("add_to_library is not built yet")
    }

    /// Deletes a library song, album or playlist from the library.
    pub fn delete_from_library(&self, item: &Item) -> Result<()> {
        let _ = item;
        bail!("delete_from_library is not built yet")
    }

    /// Appends songs (by catalogue or library id) to an editable library playlist.
    pub fn add_to_playlist(&self, playlist_library_id: &str, songs: &[Song]) -> Result<()> {
        let _ = (playlist_library_id, songs);
        bail!("add_to_playlist is not built yet")
    }

    /// Creates a library playlist, optionally with songs; returns it.
    pub fn create_playlist(&self, name: &str, description: &str, songs: &[Song]) -> Result<Playlist> {
        let _ = (name, description, songs);
        bail!("create_playlist is not built yet")
    }

    /// A song's credits (View Credits).
    pub fn song_credits(&self, song_id: &str) -> Result<Vec<Credit>> {
        let _ = song_id;
        bail!("song_credits is not built yet")
    }

    /// The catalogue ids of a song's artist and album (Go to Artist, Go to Album).
    pub fn song_links(&self, song_id: &str) -> Result<(Option<String>, Option<String>)> {
        let _ = song_id;
        bail!("song_links is not built yet")
    }
}
