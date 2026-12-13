//! The search view (SEARCH track): the web app's search in the terminal, and the browse
//! categories shown while the search box is empty.
//!
//! The view is one list of rows under one cursor, in sections, each under a header row (the
//! cursor never rests on a header):
//!
//! - Top Results: Apple Music's best matches, of any kind (once Apple Music answered);
//! - your library: its Songs (no header when they come first), Albums, Artists and Playlists,
//!   from the local mirror, so they are there as you type;
//! - Apple Music: a header that says how the search stands ("Searching Apple Music...", why it
//!   failed, or what it found), then its Artists, Albums, Songs, Playlists, Stations and Radio
//!   Shows (without the songs already among the library results, and the albums the library
//!   holds).
//!
//! The catalogue is asked once per query (one request answers every kind: see crate::online),
//! a channel send and never a wait; an answer for any query but the one in the box is ignored.
//! When it comes, the row under the cursor stays under it (Top Results appear above without
//! moving the selection), so Enter right after typing plays the library's best match whatever
//! the network does.
//!
//! Enter on a song plays it (the rest of its section follows in the queue); on an album it opens
//! in place of the rows (Esc returns); a library artist opens the library artist view, an Apple
//! Music artist its page; a library playlist opens from the library, an Apple Music one as its
//! page; a station plays; a radio show or a category opens its page. `.` opens the actions
//! menu for any row.
//!
//! With the box empty the view lists Apple Music's browse categories (Charts among them) and the
//! genres, asked of the browse worker the first time the view shows them; Enter opens one (a
//! genre's charts and room, a room's shelves).
//!
//! Also here: an artist's page plays its top songs (`P`, `S` shuffled) and favourites the
//! artist (`F`).
//!
//! This module is a child of `app` (it works on the app's own state, as `app.rs` does); `app`
//! re-exports its types.

use super::{owned_albums, playable, App, Cursor, ListRef, Opened, ALBUM_RESULTS, SEARCH_LIMIT};
use crate::app::pages::{BrowseRequest, Load, CHARTS, PAGE_LIFE};
use crate::catalog::{album_key, Catalog};
use crate::engine::EngineLink;
use crate::online::Found;
use crossterm::event::KeyCode;
use prestissimo_apple::browse::{Category, Item, Page, Shelf, Show, Station};
use prestissimo_apple::{Album, Artist, Playlist, Song};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

/// Most library artists the "Artists" section shows for one query.
pub const ARTIST_RESULTS: usize = 25;
/// Most library playlists the "Playlists" section shows for one query.
pub const PLAYLIST_RESULTS: usize = 25;
/// The page key of the browse categories (asked of the browse worker).
pub const LANDING: &str = "search:browse";

/// The search view's state: the box, the library's results, Apple Music's answer, the browse
/// categories and the cursor over all of them.
#[derive(Debug, Default)]
pub struct SearchState {
    pub query: String,
    /// Byte offset of the caret in `query`.
    pub caret: usize,
    pub focused: bool,
    /// Library songs matching the query.
    pub results: Vec<Song>,
    /// Library albums matching the query (the "Albums" section), best first.
    pub albums: Vec<Album>,
    /// Library artists matching the query by name, best first.
    pub artists: Vec<Artist>,
    /// Library playlists matching the query by name, best first.
    pub playlists: Vec<Playlist>,
    pub cursor: Cursor,
    /// Apple Music's answer for the query.
    pub catalog: CatalogSection,
    /// An album opened from the rows, listed in their place. The rows' cursor stays where it
    /// was, so Esc returns to it.
    pub album: Option<SearchAlbum>,
    /// The browse categories shown while the box is empty.
    pub landing: Landing,
    /// The query changed and results are stale; searched once per batch of keys.
    pub(crate) dirty: bool,
}

/// Where the Apple Music section stands for the current query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CatalogState {
    /// No section: no catalogue search is hooked up, or the query is too short.
    #[default]
    Off,
    /// Asked; the answer has not come yet.
    Pending,
    /// Answered (possibly with nothing).
    Ready,
    /// The search failed; a short reason ("offline").
    Failed(String),
}

/// Apple Music's part of the search view.
#[derive(Debug, Default)]
pub struct CatalogSection {
    /// The query it answers, as [`crate::online::query_key`] has it; empty while off.
    pub(crate) key: String,
    /// Apple Music's answer as it came.
    pub(crate) raw: Found,
    /// Per album of the answer, whether the library holds it (anywhere, not only among the
    /// album results shown): [`Catalog::owned_albums`], asked when the answer comes and again
    /// when the library reloads. Empty when that failed.
    pub(crate) owned: Vec<bool>,
    /// What the sections list (see [`SearchState::filter_catalog`]).
    pub top: Vec<Item>,
    pub artists: Vec<Artist>,
    /// Without the albums the library holds.
    pub albums: Vec<Album>,
    /// Without the songs already among the library results.
    pub songs: Vec<Song>,
    /// Without the playlists already among the library results.
    pub playlists: Vec<Playlist>,
    pub stations: Vec<Station>,
    pub shows: Vec<Show>,
    pub state: CatalogState,
}

impl CatalogSection {
    /// How many songs Apple Music answered with, before those in the library were dropped.
    pub fn found(&self) -> usize {
        self.raw.songs.len()
    }

    /// How many albums Apple Music answered with, before those in the library were dropped.
    pub fn albums_found(&self) -> usize {
        self.raw.albums.len()
    }

    /// Whether Apple Music found anything at all (before anything was dropped).
    pub fn found_any(&self) -> bool {
        !self.raw.is_empty()
    }

    /// The rows its sections list (Top Results not counted: they repeat the others).
    pub fn listed(&self) -> usize {
        self.artists.len() + self.albums.len() + self.songs.len() + self.playlists.len() + self.stations.len() + self.shows.len()
    }
}

/// An album opened from the search results: its tracks, listed in place of the results.
#[derive(Debug)]
pub struct SearchAlbum {
    pub open: Opened<Album>,
    /// An Apple Music album, not a library one.
    pub from_catalog: bool,
    /// The catalogue id whose tracks are on their way from the album worker ("Loading...");
    /// None once they came (an empty list then means they could not be loaded).
    pub loading: Option<String>,
    /// The query it was opened from: a search for any other query closes it.
    pub(crate) query: String,
}

/// The browse categories (Apple's categories, the charts and the genres).
#[derive(Debug, Default)]
pub struct Landing {
    pub state: LandingState,
    /// Its shelves of categories ("Browse Categories", "Genres").
    pub shelves: Vec<Shelf>,
    /// When they came.
    pub(crate) loaded_at: Option<Instant>,
    /// A fresh copy was asked for; the shelves shown stay until it comes.
    pub(crate) refreshing: bool,
}

/// Where the browse categories stand.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LandingState {
    /// Not asked (no browse source).
    #[default]
    Off,
    Loading,
    /// A short reason.
    Failed(String),
    Ready,
}

/// A section of the list, in the order they are listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// While the box is empty: shelf `i` of the browse categories.
    Browse(usize),
    /// While the box is empty: the browse categories' header while they load or failed.
    BrowseStatus,
    Top,
    /// The library's songs.
    Songs,
    Albums,
    Artists,
    Playlists,
    /// Apple Music's header (how the search stands); it lists nothing itself.
    AppleMusic,
    CatalogArtists,
    CatalogAlbums,
    CatalogSongs,
    CatalogPlaylists,
    CatalogStations,
    CatalogShows,
}

impl Section {
    /// A section of the library's results.
    pub fn in_library(self) -> bool {
        matches!(self, Section::Songs | Section::Albums | Section::Artists | Section::Playlists)
    }
}

/// One row of the search view's list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SearchRow<'a> {
    /// A section's header (never selected).
    Header(Section),
    /// A library song.
    Library(&'a Song),
    /// A library album.
    Album(&'a Album),
    /// A library artist.
    Artist(&'a Artist),
    /// A library playlist.
    Playlist(&'a Playlist),
    /// One of the Top Results.
    Top(&'a Item),
    /// An Apple Music song.
    Catalog(&'a Song),
    CatalogAlbum(&'a Album),
    CatalogArtist(&'a Artist),
    CatalogPlaylist(&'a Playlist),
    Station(&'a Station),
    Show(&'a Show),
    /// A browse category (or whatever else Apple puts on the browse shelves).
    Category(&'a Item),
}

impl SearchRow<'_> {
    /// The row as an item of its kind (what `.` and Enter act on); None for a header.
    pub fn item(self) -> Option<Item> {
        Some(match self {
            SearchRow::Header(_) => return None,
            SearchRow::Library(s) | SearchRow::Catalog(s) => Item::Song(s.clone()),
            SearchRow::Album(a) | SearchRow::CatalogAlbum(a) => Item::Album(a.clone()),
            SearchRow::Artist(a) | SearchRow::CatalogArtist(a) => Item::Artist(a.clone()),
            SearchRow::Playlist(p) | SearchRow::CatalogPlaylist(p) => Item::Playlist(p.clone()),
            SearchRow::Station(s) => Item::Station(s.clone()),
            SearchRow::Show(s) => Item::Show(s.clone()),
            SearchRow::Top(i) | SearchRow::Category(i) => i.clone(),
        })
    }
}

/// One section as laid out: whether it has a header row, and its rows below that.
#[derive(Clone, Copy, Debug)]
struct Part {
    section: Section,
    header: bool,
    len: usize,
}

/// The most sections a list has (the search's dozen; the browse shelves past this are not shown).
const MAX_PARTS: usize = 16;

/// The sections of the list in order, on the stack (asked for every row drawn).
struct Layout {
    parts: [Part; MAX_PARTS],
    n: usize,
}

impl Layout {
    fn new() -> Layout {
        Layout { parts: [Part { section: Section::Songs, header: false, len: 0 }; MAX_PARTS], n: 0 }
    }

    fn push(&mut self, section: Section, header: bool, len: usize) {
        if self.n < MAX_PARTS && (header || len > 0) {
            self.parts[self.n] = Part { section, header, len };
            self.n += 1;
        }
    }

    fn iter(&self) -> impl Iterator<Item = &Part> {
        self.parts[..self.n].iter()
    }
}

impl SearchState {
    pub(crate) fn insert(&mut self, c: char) {
        self.query.insert(self.caret, c);
        self.caret += c.len_utf8();
        self.dirty = true;
    }

    /// Whether the Apple Music section is shown.
    pub fn catalog_shown(&self) -> bool {
        self.catalog.state != CatalogState::Off
    }

    /// The box is empty (blank): the browse categories show instead of results.
    pub fn browsing(&self) -> bool {
        self.query.trim().is_empty()
    }

    fn layout(&self) -> Layout {
        let mut l = Layout::new();
        if self.browsing() {
            match self.landing.state {
                LandingState::Off => {}
                LandingState::Loading | LandingState::Failed(_) if self.landing.shelves.is_empty() => l.push(Section::BrowseStatus, true, 0),
                _ => {
                    for (i, shelf) in self.landing.shelves.iter().enumerate() {
                        l.push(Section::Browse(i), !shelf.items.is_empty(), shelf.items.len());
                    }
                }
            }
            return l;
        }
        let c = &self.catalog;
        let ready = c.state == CatalogState::Ready;
        let top = if ready { c.top.len() } else { 0 };
        l.push(Section::Top, top > 0, top);
        // The library's songs need a header only below the Top Results.
        l.push(Section::Songs, top > 0 && !self.results.is_empty(), self.results.len());
        l.push(Section::Albums, !self.albums.is_empty(), self.albums.len());
        l.push(Section::Artists, !self.artists.is_empty(), self.artists.len());
        l.push(Section::Playlists, !self.playlists.is_empty(), self.playlists.len());
        if self.catalog_shown() {
            l.push(Section::AppleMusic, true, 0);
            if ready {
                for (section, n) in [
                    (Section::CatalogArtists, c.artists.len()),
                    (Section::CatalogAlbums, c.albums.len()),
                    (Section::CatalogSongs, c.songs.len()),
                    (Section::CatalogPlaylists, c.playlists.len()),
                    (Section::CatalogStations, c.stations.len()),
                    (Section::CatalogShows, c.shows.len()),
                ] {
                    l.push(section, n > 0, n);
                }
            }
        }
        l
    }

    /// Rows of the list, headers included.
    pub fn row_count(&self) -> usize {
        self.layout().iter().map(|p| p.header as usize + p.len).sum()
    }

    /// The sections listed, in order.
    pub fn sections(&self) -> Vec<Section> {
        self.layout().iter().map(|p| p.section).collect()
    }

    pub fn row(&self, i: usize) -> Option<SearchRow<'_>> {
        let mut at = i;
        for p in self.layout().iter() {
            if p.header {
                if at == 0 {
                    return Some(SearchRow::Header(p.section));
                }
                at -= 1;
            }
            if at < p.len {
                return self.item_row(p.section, at);
            }
            at -= p.len;
        }
        None
    }

    /// Row `j` of a section's items.
    fn item_row(&self, section: Section, j: usize) -> Option<SearchRow<'_>> {
        let c = &self.catalog;
        Some(match section {
            Section::Browse(i) => SearchRow::Category(self.landing.shelves.get(i)?.items.get(j)?),
            Section::BrowseStatus | Section::AppleMusic => return None,
            Section::Top => SearchRow::Top(c.top.get(j)?),
            Section::Songs => SearchRow::Library(self.results.get(j)?),
            Section::Albums => SearchRow::Album(self.albums.get(j)?),
            Section::Artists => SearchRow::Artist(self.artists.get(j)?),
            Section::Playlists => SearchRow::Playlist(self.playlists.get(j)?),
            Section::CatalogArtists => SearchRow::CatalogArtist(c.artists.get(j)?),
            Section::CatalogAlbums => SearchRow::CatalogAlbum(c.albums.get(j)?),
            Section::CatalogSongs => SearchRow::Catalog(c.songs.get(j)?),
            Section::CatalogPlaylists => SearchRow::CatalogPlaylist(c.playlists.get(j)?),
            Section::CatalogStations => SearchRow::Station(c.stations.get(j)?),
            Section::CatalogShows => SearchRow::Show(c.shows.get(j)?),
        })
    }

    /// The section row `i` lies in (its header row included).
    pub fn section_of(&self, i: usize) -> Option<Section> {
        let mut at = i;
        for p in self.layout().iter() {
            let n = p.header as usize + p.len;
            if at < n {
                return Some(p.section);
            }
            at -= n;
        }
        None
    }

    /// Where a section starts: its header row (or its first row when it has none).
    pub fn section_row(&self, section: Section) -> Option<usize> {
        let mut row = 0;
        for p in self.layout().iter() {
            if p.section == section {
                return Some(row);
            }
            row += p.header as usize + p.len;
        }
        None
    }

    /// The row of the Apple Music header, when the section is shown.
    pub fn header_row(&self) -> Option<usize> {
        self.section_row(Section::AppleMusic)
    }

    /// The row of item `j` of a section.
    fn row_of(&self, section: Section, j: usize) -> Option<usize> {
        let mut row = 0;
        for p in self.layout().iter() {
            row += p.header as usize;
            if p.section == section {
                return (j < p.len).then_some(row + j);
            }
            row += p.len;
        }
        None
    }

    /// The section and index within it of the item on row `i` (None for headers).
    fn spot(&self, i: usize) -> Option<(Section, usize)> {
        let mut at = i;
        for p in self.layout().iter() {
            if p.header {
                if at == 0 {
                    return None;
                }
                at -= 1;
            }
            if at < p.len {
                return Some((p.section, at));
            }
            at -= p.len;
        }
        None
    }

    /// Whether row `i` is a section header.
    pub(crate) fn is_header(&self, i: usize) -> bool {
        matches!(self.row(i), Some(SearchRow::Header(_)))
    }

    /// The song on row `i` (None for other rows, headers and past the end).
    pub fn song_at(&self, i: usize) -> Option<&Song> {
        match self.row(i)? {
            SearchRow::Library(s) | SearchRow::Catalog(s) | SearchRow::Top(Item::Song(s)) => Some(s),
            _ => None,
        }
    }

    /// The album on row `i`, and whether it is an Apple Music album.
    pub fn album_at(&self, i: usize) -> Option<(&Album, bool)> {
        match self.row(i)? {
            SearchRow::Album(a) => Some((a, false)),
            SearchRow::CatalogAlbum(a) | SearchRow::Top(Item::Album(a)) => Some((a, true)),
            _ => None,
        }
    }

    /// The item on row `i`, of whatever kind (None for headers).
    pub fn item_at(&self, i: usize) -> Option<Item> {
        self.row(i)?.item()
    }

    /// The list and index within it of the song on row `i` (None for other rows).
    pub(super) fn target(&self, i: usize) -> Option<(ListRef, usize)> {
        match self.spot(i)? {
            (Section::Songs, j) => Some((ListRef::Search, j)),
            (Section::CatalogSongs, j) => Some((ListRef::Catalog, j)),
            (Section::Top, j) => matches!(self.catalog.top.get(j), Some(Item::Song(_))).then_some((ListRef::SearchTop, j)),
            _ => None,
        }
    }

    /// The first row that is not a header.
    fn first_selectable(&self) -> Option<usize> {
        (0..self.row_count()).find(|&i| !self.is_header(i))
    }

    /// Moves the selection off a section header: to the nearest row below that is not one when
    /// `down`, else above; the other way when there is none that side. Stays put when only
    /// headers are left.
    pub(crate) fn step_off_header(&mut self, down: bool, rows: usize) {
        let at = self.cursor.selected;
        if !self.is_header(at) {
            return;
        }
        let len = self.row_count();
        // Headers never come more than two in a row, so these stop within a few rows.
        let below = (at + 1..len).find(|&i| !self.is_header(i));
        let above = (0..at).rev().find(|&i| !self.is_header(i));
        if let Some(to) = if down { below.or(above) } else { above.or(below) } {
            self.cursor.selected = to;
            self.cursor.fit(len, rows);
        }
    }

    /// The cursor for a fresh list: on the library's first result (Enter plays the library's
    /// best match, whatever Apple Music answers), else on the first row that is not a header.
    pub(crate) fn reset_cursor(&mut self, rows: usize) {
        self.cursor = Cursor::default();
        let first_library =
            [Section::Songs, Section::Albums, Section::Artists, Section::Playlists].into_iter().find_map(|s| self.row_of(s, 0));
        self.cursor.selected = first_library.or_else(|| self.first_selectable()).unwrap_or(0);
        self.cursor.fit(self.row_count(), rows);
    }

    /// The cursor after the rows changed under it: on the same item when it is still listed,
    /// else (it waited on a header) on the first row that is not a header.
    fn keep_cursor(&mut self, spot: Option<(Section, usize)>, rows: usize) {
        let len = self.row_count();
        match spot.and_then(|(s, j)| self.row_of(s, j)) {
            Some(row) => self.cursor.selected = row,
            None => {
                self.cursor.selected = self.first_selectable().unwrap_or(0);
                if spot.is_none() {
                    self.cursor.top = 0;
                }
            }
        }
        self.cursor.fit(len, rows);
    }

    /// Rebuilds the Apple Music sections from its answer: songs already among the library
    /// results (same catalogue id) are dropped, and so are albums the library holds (as `owned`
    /// has them, or, should that have failed, among the library album results: same catalogue
    /// id, or same name and artist) and playlists among the library's playlist results.
    pub(crate) fn filter_catalog(&mut self) {
        let c = &mut self.catalog;
        c.top.clone_from(&c.raw.top);
        c.artists.clone_from(&c.raw.artists);
        c.stations.clone_from(&c.raw.stations);
        c.shows.clone_from(&c.raw.shows);
        let in_library: HashSet<&str> = self.results.iter().filter_map(|s| s.catalog_id.as_deref()).collect();
        c.songs = c.raw.songs.iter().filter(|s| s.catalog_id.as_deref().is_none_or(|id| !in_library.contains(id))).cloned().collect();
        let ids: HashSet<&str> = self.albums.iter().filter_map(|a| a.catalog_id.as_deref()).collect();
        let keys: HashSet<(String, String)> = if c.raw.albums.is_empty() { HashSet::new() } else { self.albums.iter().map(album_key).collect() };
        let owned = &c.owned;
        c.albums = c
            .raw
            .albums
            .iter()
            .enumerate()
            .filter(|&(i, a)| {
                !owned.get(i).copied().unwrap_or(false) && !a.catalog_id.as_deref().is_some_and(|id| ids.contains(id)) && !keys.contains(&album_key(a))
            })
            .map(|(_, a)| a.clone())
            .collect();
        let lists: HashSet<&str> = self.playlists.iter().filter_map(|p| p.catalog_id.as_deref()).collect();
        c.playlists = c.raw.playlists.iter().filter(|p| p.catalog_id.as_deref().is_none_or(|id| !lists.contains(id))).cloned().collect();
    }
}

/// The playable songs of the Top Results from item `i` on.
pub(crate) fn top_songs_from(top: &[Item], i: usize) -> Vec<Arc<Song>> {
    top.get(i..)
        .unwrap_or_default()
        .iter()
        .filter_map(|it| match it {
            Item::Song(s) if playable(s) => Some(Arc::new(s.clone())),
            _ => None,
        })
        .collect()
}

/// An artist page's top songs: its "Top Songs" shelf, else its first shelf of songs only.
fn artist_top_songs(page: &Page) -> Vec<Arc<Song>> {
    let songs_only = |s: &&Shelf| !s.items.is_empty() && s.items.iter().all(|i| matches!(i, Item::Song(_)));
    let shelf = page.shelves.iter().find(|s| s.title.trim().eq_ignore_ascii_case("top songs") && songs_only(s)).or_else(|| page.shelves.iter().find(songs_only));
    let Some(shelf) = shelf else { return Vec::new() };
    top_songs_from(&shelf.items, 0)
}

impl<C: Catalog, E: EngineLink> App<C, E> {
    // ---- the catalogue search ----

    /// Where catalogue searches go: the search runs elsewhere (off this thread) and answers with
    /// [`crate::inbox::Update::CatalogResults`] or `CatalogFailed`. Without it, search covers
    /// the library only.
    pub fn set_catalog_search(&mut self, search: impl FnMut(String) + 'static) {
        self.catalog_search = Some(Box::new(search));
        // A query already in the box gets its Apple Music section on the next pass.
        self.search.dirty |= crate::online::searchable(&self.search.query);
    }

    /// The search section under the cursor.
    pub fn search_cursor_section(&self) -> Option<Section> {
        self.search.section_of(self.search.cursor.selected)
    }

    /// Whether search covers Apple Music's catalogue too (a catalogue search is hooked up).
    pub fn catalog_search_on(&self) -> bool {
        self.catalog_search.is_some()
    }

    /// The Apple Music songs listed (after dropping those among the library results).
    pub fn catalog_results(&self) -> &[Song] {
        &self.search.catalog.songs
    }

    /// The Apple Music albums listed (after dropping those the library already holds).
    pub fn catalog_albums(&self) -> &[Album] {
        &self.search.catalog.albums
    }

    /// Where the Apple Music section stands for the current query.
    pub fn catalog_state(&self) -> &CatalogState {
        &self.search.catalog.state
    }

    /// Library albums matching the query (the "Albums" section).
    pub fn search_album_results(&self) -> &[Album] {
        &self.search.albums
    }

    /// Library artists matching the query (the "Artists" section).
    pub fn search_artist_results(&self) -> &[Artist] {
        &self.search.artists
    }

    /// Library playlists matching the query (the "Playlists" section).
    pub fn search_playlist_results(&self) -> &[Playlist] {
        &self.search.playlists
    }

    /// The album opened from the search results, if one is.
    pub fn search_album(&self) -> Option<&SearchAlbum> {
        self.search.album.as_ref()
    }

    /// Where the tracks of an Apple Music album opened from search are asked for: the fetch runs
    /// elsewhere (off this thread) and answers with
    /// [`crate::inbox::Update::CatalogAlbumTracks`]. Without it such an album opens with nothing
    /// to list.
    pub fn set_album_fetcher(&mut self, fetch: impl FnMut(String) + 'static) {
        self.album_fetcher = Some(Box::new(fetch));
    }

    /// Whether an answer for `query` is for the query the section currently waits on or shows.
    fn catalog_answer_is_current(&self, query: &str) -> bool {
        let s = &self.search;
        if !s.catalog_shown() {
            return false;
        }
        let key = crate::online::query_key(query);
        // Against the box too: a query edited in this batch but not yet searched makes the
        // section's key stale.
        key == s.catalog.key && key == crate::online::query_key(&s.query)
    }

    /// Apple Music's answer for `query` arrived: every section of it, filtered against the
    /// library. An answer for any query but the current one is ignored, and so is the same
    /// answer again (the worker's cache). The item under the cursor stays under it (rows that
    /// appear above it move it down); a cursor that waited on a header moves to the first row.
    pub(crate) fn set_catalog_results(&mut self, query: String, found: Found) {
        if !self.catalog_answer_is_current(&query) || self.search.catalog.state == CatalogState::Ready {
            return;
        }
        let rows = self.rows;
        let spot = self.search.spot(self.search.cursor.selected);
        let owned = owned_albums(&self.catalog, &found.albums);
        let s = &mut self.search;
        s.catalog.owned = owned;
        s.catalog.raw = found;
        s.catalog.state = CatalogState::Ready;
        s.filter_catalog();
        s.keep_cursor(spot, rows);
        self.dirty = true;
        if self.prefetch_highlight {
            // The cursor may be on a song now (an Apple Music one, after a header).
            self.update_prefetch();
        }
    }

    /// The catalogue search for `query` failed: the short reason shows in the section's header
    /// (not on the status line). Never replaces an answer already shown.
    pub(crate) fn catalog_search_failed(&mut self, query: String, message: String) {
        if !self.catalog_answer_is_current(&query) || self.search.catalog.state != CatalogState::Pending {
            return;
        }
        // One short line, whatever came in.
        let message: String = message.chars().map(|c| if c.is_control() { ' ' } else { c }).take(80).collect();
        self.search.catalog.state = CatalogState::Failed(message.trim().to_string());
        self.dirty = true;
    }

    /// The tracks of the Apple Music album open in the search view arrived: listed in place of
    /// "Loading...". Empty means they could not be loaded. An answer for any other album (one the
    /// user went back from), or a second answer, is ignored.
    pub(crate) fn set_catalog_album_tracks(&mut self, album_id: String, songs: Vec<Song>) {
        let rows = self.open_rows();
        let Some(a) = self.search.album.as_mut().filter(|a| a.loading.as_deref() == Some(album_id.as_str())) else {
            return;
        };
        a.loading = None;
        a.open.songs = songs.into_iter().map(Arc::new).collect();
        a.open.cursor = Cursor::default();
        a.open.cursor.fit(a.open.songs.len(), rows);
        self.dirty = true;
        if self.prefetch_highlight {
            // The first track is under the cursor now.
            self.update_prefetch();
        }
    }

    // ---- the library search ----

    /// Searches the library for the query in the box (songs, albums, artists, playlists), then
    /// lets the Apple Music section follow it; with the box empty, the browse categories show.
    pub(crate) fn run_search(&mut self) {
        let rows = self.rows;
        let s = &mut self.search;
        s.dirty = false;
        // A new query closes an album opened from the old one's results. The same query searched
        // again (the library reloaded after a sync) keeps it open, and keeps the results' cursor
        // under it where it was, for Esc.
        if s.album.as_ref().is_some_and(|a| a.query != s.query) {
            s.album = None;
        }
        let keep_cursor = s.album.is_some();
        if s.browsing() {
            s.results.clear();
            s.albums.clear();
            s.artists.clear();
            s.playlists.clear();
        } else {
            let mut failed: Option<String> = None;
            let mut note = |what: &str, e: anyhow::Error| {
                failed.get_or_insert_with(|| format!("{what} failed: {e:#}"));
            };
            s.results = self.catalog.search_local(&s.query, SEARCH_LIMIT).unwrap_or_else(|e| {
                note("Search", e);
                Vec::new()
            });
            s.albums = self.catalog.search_albums(&s.query, ALBUM_RESULTS).unwrap_or_else(|e| {
                note("Album search", e);
                Vec::new()
            });
            s.artists = self.catalog.search_artists(&s.query, ARTIST_RESULTS).unwrap_or_else(|e| {
                note("Artist search", e);
                Vec::new()
            });
            s.playlists = self.catalog.search_playlists(&s.query, PLAYLIST_RESULTS).unwrap_or_else(|e| {
                note("Playlist search", e);
                Vec::new()
            });
            if let Some(msg) = failed {
                self.status = Some(msg);
            }
        }
        // Hide explicit songs (SETTINGS track, see crate::settings).
        self.drop_explicit_results();
        self.refresh_catalog_section();
        let s = &mut self.search;
        if keep_cursor {
            s.cursor.fit(s.row_count(), rows);
            s.step_off_header(true, rows);
        } else {
            s.reset_cursor(rows);
        }
        if self.search.browsing() {
            self.ensure_landing(true);
        }
        self.dirty = true;
    }

    /// After a library search: the Apple Music section follows the query. A new query (by
    /// [`crate::online::query_key`]) asks the catalogue search, which is a channel send and never
    /// a wait, and shows the section as pending; the same query (only case or outer spaces
    /// changed, or the library reloaded) keeps its answer, filtered again against the new library
    /// results, but a failed search for it is asked again: the library reloads after a sync, so
    /// the network may be back, and the worker remembers no failures. Queries under
    /// [`crate::online::MIN_QUERY_CHARS`] characters have no section and are never sent.
    fn refresh_catalog_section(&mut self) {
        let s = &mut self.search;
        let Some(ask) = self.catalog_search.as_mut().filter(|_| crate::online::searchable(&s.query)) else {
            s.catalog = CatalogSection::default();
            return;
        };
        let key = crate::online::query_key(&s.query);
        if key != s.catalog.key {
            s.catalog = CatalogSection { key, state: CatalogState::Pending, ..CatalogSection::default() };
            ask(s.query.clone());
        } else if matches!(s.catalog.state, CatalogState::Failed(_)) {
            s.catalog.state = CatalogState::Pending;
            ask(s.query.clone());
        } else {
            // The library may have changed (a sync): which of Apple Music's albums it holds too.
            if !s.catalog.raw.albums.is_empty() {
                s.catalog.owned = owned_albums(&self.catalog, &s.catalog.raw.albums);
            }
            s.filter_catalog();
        }
    }

    // ---- Enter, a and A ----

    /// Enter in the search view: on a song it plays (the queue becomes the rest of its section);
    /// on an album it opens it in place; an artist, playlist, radio show or category opens;
    /// a station plays. In an opened album the track plays and the rest of the album follows.
    /// Nothing on a header (or an empty list).
    pub(crate) fn activate_search(&mut self) {
        if let Some(a) = &self.search.album {
            let i = a.open.cursor.selected;
            self.play_list(ListRef::SearchAlbum, i);
            return;
        }
        let i = self.search.cursor.selected;
        if let Some((list, j)) = self.search.target(i) {
            self.play_list(list, j);
            return;
        }
        if let Some((album, from_catalog)) = self.search.album_at(i) {
            let album = album.clone();
            self.open_search_album(album, from_catalog);
            return;
        }
        match self.search.row(i) {
            // A library artist: what the library holds of them.
            Some(SearchRow::Artist(a)) => {
                let a = a.clone();
                self.open_library_artist(a);
            }
            Some(row) => {
                if let Some(item) = row.item() {
                    self.open_item(item);
                }
            }
            None => {}
        }
    }

    /// Whether Enter from the search box acts on a row (and so leaves the box, like a
    /// launcher): any row but a header or a song that cannot be played.
    pub(crate) fn enter_leaves_box(&self) -> bool {
        let s = &self.search;
        if s.album.is_some() {
            return false;
        }
        match s.row(s.cursor.selected) {
            None | Some(SearchRow::Header(_)) => false,
            Some(_) => s.song_at(s.cursor.selected).is_none_or(playable),
        }
    }

    /// Opens an album from the search results in their place. A library album lists its songs at
    /// once; an Apple Music album asks the album worker for its tracks (a channel send, never a
    /// wait) and shows "Loading..." until they come.
    fn open_search_album(&mut self, album: Album, from_catalog: bool) {
        let (songs, loading) = if from_catalog {
            match (album.catalog_id.clone(), self.album_fetcher.as_mut()) {
                (Some(id), Some(fetch)) => {
                    fetch(id.clone());
                    (Vec::new(), Some(id))
                }
                // Nothing to ask (no album worker, or no id): it opens with nothing to list.
                _ => (Vec::new(), None),
            }
        } else {
            // A search result: Hide explicit songs keeps its explicit songs out.
            match self.catalog.album_songs(&album).map(|songs| self.without_explicit(songs)) {
                Ok(songs) => (songs, None),
                Err(e) => {
                    self.status = Some(format!("Loading the album failed: {e:#}"));
                    self.dirty = true;
                    return;
                }
            }
        };
        let mut open = Opened::new(album, songs);
        open.cursor.fit(open.songs.len(), self.open_rows());
        let query = self.search.query.clone();
        self.search.album = Some(SearchAlbum { open, from_catalog, loading, query });
        // Like opening a folder: the next keys (j, k, Enter, Esc) act on its tracks, not the query.
        self.search.focused = false;
        self.dirty = true;
    }

    /// What `a` and `A` add from the search view: the selected song, every song of a library
    /// album or playlist (an Apple Music one's are known once it is open), or the opened album's
    /// track; None for rows with no songs to add (artists, stations, categories, headers).
    pub(crate) fn search_selection_for_queue(&mut self) -> Option<Vec<Arc<Song>>> {
        let all = |songs: Vec<Song>| -> Vec<Arc<Song>> { songs.into_iter().filter(playable).map(Arc::new).collect() };
        if let Some(a) = &self.search.album {
            return a.open.songs.get(a.open.cursor.selected).map(|s| if playable(s) { vec![s.clone()] } else { Vec::new() });
        }
        let i = self.search.cursor.selected;
        if let Some(s) = self.search.song_at(i) {
            return Some(if playable(s) { vec![Arc::new(s.clone())] } else { Vec::new() });
        }
        let open_first = |what: &str| format!("Open the {what} (Enter) to add its songs");
        match self.search.row(i)? {
            // A library album or playlist: all of it, as on the Albums and Playlists views (but
            // a search result: without its explicit songs while they are hidden).
            SearchRow::Album(a) => {
                let a = a.clone();
                let songs = self.catalog.album_songs(&a).map(|v| self.without_explicit(v));
                songs.map(all).map_err(|e| self.status = Some(format!("{e:#}"))).ok()
            }
            SearchRow::Playlist(p) => {
                let p = p.clone();
                let songs = self.catalog.playlist_songs(&p).map(|v| self.without_explicit(v));
                songs.map(all).map_err(|e| self.status = Some(format!("{e:#}"))).ok()
            }
            SearchRow::CatalogAlbum(_) | SearchRow::Top(Item::Album(_)) => {
                self.status = Some(open_first("album"));
                self.dirty = true;
                None
            }
            SearchRow::CatalogPlaylist(_) | SearchRow::Top(Item::Playlist(_)) => {
                self.status = Some(open_first("playlist"));
                self.dirty = true;
                None
            }
            _ => None,
        }
    }

    // ---- the browse categories ----

    /// Asks for the browse categories when the box is empty and they are not here: the first
    /// time the view shows them; again after a failure or once they are older than
    /// [`PAGE_LIFE`] when `retry` (the view shown again, the box emptied). A channel send, no
    /// timer; nothing without a browse source.
    pub(crate) fn ensure_landing(&mut self, retry: bool) {
        if !self.search.browsing() {
            return;
        }
        let Some(ask) = self.browse.as_mut() else { return };
        let l = &mut self.search.landing;
        let stale = !l.refreshing && l.loaded_at.is_none_or(|t| t.elapsed() >= PAGE_LIFE);
        let now = match l.state {
            LandingState::Off => true,
            LandingState::Failed(_) => retry,
            LandingState::Ready => retry && stale,
            LandingState::Loading => false,
        };
        if !now {
            return;
        }
        ask(BrowseRequest::Page(LANDING.into()));
        if l.state == LandingState::Ready {
            l.refreshing = true;
        } else {
            l.state = LandingState::Loading;
            l.shelves.clear();
        }
        self.dirty = true;
    }

    /// `r` while the browse categories could not be loaded: asked again. False (the key is
    /// repeat's) otherwise.
    pub(crate) fn retry_landing(&mut self) -> bool {
        let shown = self.view == super::View::Search && self.search.album.is_none() && self.search.browsing();
        if !shown || self.browse.is_none() || !matches!(self.search.landing.state, LandingState::Failed(_)) {
            return false;
        }
        self.ensure_landing(true);
        true
    }

    /// The browse categories arrived (or could not be loaded: the reason shows in their header;
    /// categories already shown stay).
    pub(crate) fn landing_arrived(&mut self, page: Result<Page, String>) {
        let l = &mut self.search.landing;
        if l.state != LandingState::Loading && !l.refreshing {
            return;
        }
        l.refreshing = false;
        match page {
            Ok(page) => {
                l.shelves = page.shelves.into_iter().filter(|s| !s.items.is_empty()).collect();
                l.state = LandingState::Ready;
                l.loaded_at = Some(Instant::now());
            }
            Err(_) if l.state == LandingState::Ready => {}
            Err(why) => {
                let why = crate::app::pages::one_line(&why, 80);
                l.state = LandingState::Failed(if why.is_empty() { "Apple Music did not answer".into() } else { why });
            }
        }
        if self.search.browsing() && self.search.album.is_none() {
            let rows = self.rows;
            let spot = self.search.spot(self.search.cursor.selected);
            self.search.keep_cursor(spot, rows);
        }
        self.dirty = true;
    }

    /// Opens a browse category's page: a genre's (its charts and room), the charts, or a room.
    pub(crate) fn open_category(&mut self, c: Category) {
        let key = prestissimo_apple::search::category_key(&c);
        let label = if key == CHARTS { "Charts".to_string() } else { c.name.clone() };
        self.open_page_labelled(&key, &label);
    }

    // ---- an artist's page: Play, Shuffle, Favourite ----

    /// `P`, `S` and `F` on an Apple Music artist's page: play the artist's top songs in order,
    /// shuffled, or favourite the artist (Remove from Favourites when they are one). False for
    /// any other key or page.
    pub(crate) fn artist_page_key(&mut self, code: KeyCode) -> bool {
        let KeyCode::Char(c @ ('P' | 'S' | 'F')) = code else { return false };
        let Some(p) = self.shown_page() else { return false };
        let Some(id) = p.key.strip_prefix("artist:").map(str::trim).filter(|id| !id.is_empty()) else { return false };
        match c {
            'F' => {
                let artist = Artist { catalog_id: Some(id.to_string()), name: p.title().to_string(), ..Artist::default() };
                self.toggle_favourite(Item::Artist(artist));
            }
            _ if p.load != Load::Ready => {
                self.status = Some("The artist's page is still loading".into());
                self.dirty = true;
            }
            shuffle => {
                let songs = artist_top_songs(&p.page);
                self.play_all(songs, shuffle == 'S');
            }
        }
        true
    }

    /// Whether the page shown is an artist's from Apple Music (`P`, `S` and `F` work there).
    pub fn artist_page_shown(&self) -> bool {
        self.shown_page().is_some_and(|p| p.key.starts_with("artist:"))
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
