//! The app state: views, the play queue, the player as the engine reports it, and every key
//! binding. No terminal and no clock reads beyond stamping engine events, so all of it runs under
//! unit tests with a fake catalogue and a recording engine.

use crate::catalog::Catalog;
use crate::engine::EngineLink;
use crate::queue::{Queue, Repeat};
use crate::rng::Rng;
use crate::state::Saved;
use prestissimo_apple::{Album, LyricLine, Playlist, Song};
use prestissimo_protocol::{Command, Event};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Most search results shown for one query.
pub const SEARCH_LIMIT: usize = 500;
pub const SEEK_STEP: f64 = 5.0;
pub const VOLUME_STEP: i16 = 5;
/// Previous restarts the song instead once it has played this long (seconds).
pub const RESTART_AFTER: f64 = 3.0;
/// How many upcoming songs the engine warms.
pub const PREFETCH_AHEAD: usize = 2;
/// Rows kept around the visible part of the songs list, each side.
const WINDOW_MARGIN: usize = 256;
const ALBUM_PAGE: usize = 2000;
const MAX_ALBUMS: usize = 1_000_000;
/// The progress bar never runs further than this past the engine's last position report.
const MAX_INTERPOLATION: f64 = 1.0;
/// After an error about the playing song, the engine still reports positions (four a second) if
/// the song survived; silence this long means it dropped the song.
pub const ERROR_GRACE: Duration = Duration::from_secs(1);
/// After a Resume, the engine reports Playing at once if it still holds the song.
pub const RESUME_GRACE: Duration = Duration::from_secs(2);
/// An engine that exits mid-song is restarted only if it reported this recently: after a long
/// silence the song was already gone, and starting it again would surprise the listener.
pub const RETRY_WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Search,
    Songs,
    Albums,
    Playlists,
    Queue,
}

impl View {
    /// In tab order: keys 1 to 5.
    pub const ALL: [View; 5] = [View::Search, View::Songs, View::Albums, View::Playlists, View::Queue];

    /// The persisted name.
    pub fn name(self) -> &'static str {
        match self {
            View::Search => "search",
            View::Songs => "songs",
            View::Albums => "albums",
            View::Playlists => "playlists",
            View::Queue => "queue",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            View::Search => "Search",
            View::Songs => "Songs",
            View::Albums => "Albums",
            View::Playlists => "Playlists",
            View::Queue => "Queue",
        }
    }

    pub fn from_name(name: &str) -> Option<View> {
        View::ALL.into_iter().find(|v| v.name() == name)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayState {
    #[default]
    Stopped,
    Loading,
    Playing,
    Paused,
}

/// Selection and scroll position of a list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub selected: usize,
    /// First visible row.
    pub top: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
}

impl Cursor {
    /// Clamps to a list of `len` rows and scrolls so the selection is visible in `rows` rows.
    pub fn fit(&mut self, len: usize, rows: usize) {
        if len == 0 {
            *self = Cursor::default();
            return;
        }
        let rows = rows.max(1);
        self.selected = self.selected.min(len - 1);
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + rows {
            self.top = self.selected + 1 - rows;
        }
        self.top = self.top.min(len.saturating_sub(rows));
    }

    pub fn step(&mut self, nav: Nav, len: usize, rows: usize) {
        let rows = rows.max(1);
        match nav {
            Nav::Up => self.selected = self.selected.saturating_sub(1),
            Nav::Down => self.selected = self.selected.saturating_add(1),
            Nav::PageUp => {
                self.selected = self.selected.saturating_sub(rows);
                self.top = self.top.saturating_sub(rows);
            }
            Nav::PageDown => {
                self.selected = self.selected.saturating_add(rows);
                self.top = self.top.saturating_add(rows);
            }
            Nav::Top => self.selected = 0,
            Nav::Bottom => self.selected = len.saturating_sub(1),
        }
        self.fit(len, rows);
    }
}

/// Only songs with a catalogue id can be played.
pub fn playable(song: &Song) -> bool {
    song.catalog_id.is_some()
}

/// Copies of the playable songs of `v` from row `i` on (short lists: search results, a window).
fn copied_from(v: &[Song], i: usize) -> Vec<Arc<Song>> {
    v.get(i..).unwrap_or_default().iter().filter(|s| playable(s)).cloned().map(Arc::new).collect()
}

/// The playable songs of an opened list from row `i` on, shared rather than copied.
fn shared_from<T>(open: Option<&Opened<T>>, i: usize) -> Vec<Arc<Song>> {
    let Some(o) = open else { return Vec::new() };
    o.songs.get(i..).unwrap_or_default().iter().filter(|s| playable(s)).cloned().collect()
}

/// The search view's list is one list of rows: the library results, then (while a catalogue
/// search is hooked up and the query is long enough) the "Apple Music" section: a header row and
/// the catalogue songs. The cursor indexes these rows and never rests on the header.
#[derive(Debug, Default)]
pub struct SearchState {
    pub query: String,
    /// Byte offset of the caret in `query`.
    pub caret: usize,
    pub focused: bool,
    /// Library songs matching the query.
    pub results: Vec<Song>,
    pub cursor: Cursor,
    /// Apple Music catalogue songs for the query, below the library results.
    pub catalog: CatalogSection,
    /// The query changed and results are stale; searched once per batch of keys.
    dirty: bool,
}

/// Where the Apple Music section stands for the current query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CatalogState {
    /// No section: no catalogue search is hooked up, or the query is too short.
    #[default]
    Off,
    /// Asked; the answer has not come yet.
    Pending,
    /// Answered (possibly with no songs).
    Ready,
    /// The search failed; a short reason ("offline").
    Failed(String),
}

/// The Apple Music section of the search view.
#[derive(Debug, Default)]
pub struct CatalogSection {
    /// The query it answers, as [`crate::online::query_key`] has it; empty while off.
    key: String,
    /// Apple Music's answer as it came.
    raw: Vec<Song>,
    /// What the section lists: `raw` without the songs already among the library results.
    pub songs: Vec<Song>,
    pub state: CatalogState,
}

impl CatalogSection {
    /// How many songs Apple Music answered with, before those in the library were dropped.
    pub fn found(&self) -> usize {
        self.raw.len()
    }
}

/// One row of the search view's list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SearchRow<'a> {
    Library(&'a Song),
    /// The "Apple Music" section header (never selected).
    CatalogHeader,
    Catalog(&'a Song),
}

impl SearchState {
    fn insert(&mut self, c: char) {
        self.query.insert(self.caret, c);
        self.caret += c.len_utf8();
        self.dirty = true;
    }

    /// Whether the Apple Music section is shown.
    pub fn catalog_shown(&self) -> bool {
        self.catalog.state != CatalogState::Off
    }

    /// Rows of the list: library results, then the section header and its songs when shown.
    pub fn row_count(&self) -> usize {
        self.results.len() + if self.catalog_shown() { 1 + self.catalog.songs.len() } else { 0 }
    }

    /// The row of the Apple Music header, when the section is shown.
    pub fn header_row(&self) -> Option<usize> {
        self.catalog_shown().then_some(self.results.len())
    }

    pub fn row(&self, i: usize) -> Option<SearchRow<'_>> {
        let lib = self.results.len();
        if i < lib {
            return Some(SearchRow::Library(&self.results[i]));
        }
        if !self.catalog_shown() {
            return None;
        }
        match i - lib {
            0 => Some(SearchRow::CatalogHeader),
            j => self.catalog.songs.get(j - 1).map(SearchRow::Catalog),
        }
    }

    /// The song on row `i` (None for the header and past the end).
    pub fn song_at(&self, i: usize) -> Option<&Song> {
        match self.row(i)? {
            SearchRow::Library(s) | SearchRow::Catalog(s) => Some(s),
            SearchRow::CatalogHeader => None,
        }
    }

    /// The list and index within it of the song on row `i`.
    fn target(&self, i: usize) -> Option<(ListRef, usize)> {
        let lib = self.results.len();
        if i < lib {
            return Some((ListRef::Search, i));
        }
        let j = i.checked_sub(lib + 1)?;
        (self.catalog_shown() && j < self.catalog.songs.len()).then_some((ListRef::Catalog, j))
    }

    /// Moves the selection off the section header: to the row below when `down`, else above;
    /// the other way when there is nothing that side. Stays put when the header is the only row.
    fn step_off_header(&mut self, down: bool, rows: usize) {
        let Some(h) = self.header_row() else { return };
        if self.cursor.selected != h {
            return;
        }
        let len = self.row_count();
        let below = (h + 1 < len).then_some(h + 1);
        let above = h.checked_sub(1);
        if let Some(to) = if down { below.or(above) } else { above.or(below) } {
            self.cursor.selected = to;
            self.cursor.fit(len, rows);
        }
    }

    /// Rebuilds the section's list from Apple Music's answer: songs already among the library
    /// results (same catalogue id) are dropped.
    fn filter_catalog(&mut self) {
        let c = &mut self.catalog;
        if c.raw.is_empty() {
            c.songs.clear();
            return;
        }
        let in_library: std::collections::HashSet<&str> = self.results.iter().filter_map(|s| s.catalog_id.as_deref()).collect();
        c.songs = c.raw.iter().filter(|s| s.catalog_id.as_deref().is_none_or(|id| !in_library.contains(id))).cloned().collect();
    }
}

/// All library songs, by name: only a window around the visible rows is held.
#[derive(Debug, Default)]
pub struct SongsState {
    pub total: usize,
    pub offset: usize,
    pub window: Vec<Song>,
    pub cursor: Cursor,
    loaded: bool,
}

impl SongsState {
    pub fn row(&self, i: usize) -> Option<&Song> {
        i.checked_sub(self.offset).and_then(|j| self.window.get(j))
    }
}

/// An album or playlist opened to its songs (shared with the queue when played, never copied).
#[derive(Debug)]
pub struct Opened<T> {
    pub item: T,
    pub songs: Vec<Arc<Song>>,
    pub cursor: Cursor,
}

impl<T> Opened<T> {
    fn new(item: T, songs: Vec<Song>) -> Self {
        Opened { item, songs: songs.into_iter().map(Arc::new).collect(), cursor: Cursor::default() }
    }

    pub fn song(&self, i: usize) -> Option<&Song> {
        self.songs.get(i).map(|s| &**s)
    }
}

#[derive(Debug)]
pub struct Collection<T> {
    pub items: Vec<T>,
    pub cursor: Cursor,
    pub open: Option<Opened<T>>,
    loaded: bool,
}

impl<T> Default for Collection<T> {
    fn default() -> Self {
        Collection { items: Vec::new(), cursor: Cursor::default(), open: None, loaded: false }
    }
}

/// Whether the engine still holds a track for the current song.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hold {
    #[default]
    Held,
    /// We stopped it (a pause before it started): reports still in flight about it are stale,
    /// and resuming means playing it again from the paused position.
    Released,
    /// It went quiet after an error or a resume, so the engine dropped it: resuming plays it again.
    /// A later report about it means it survived after all.
    Lost,
}

/// Playback as the engine reports it (plus optimistic updates for our own commands).
#[derive(Clone, Debug, Default)]
pub struct Player {
    pub state: PlayState,
    /// Seconds, as last reported or requested.
    pub position: f64,
    pub duration: f64,
    /// What the progress bar shows: `position` moved on by the 4 Hz tick while playing.
    pub shown: f64,
    /// When `position` was last reported (or set by our own seek or resume).
    at: Option<Instant>,
    /// The engine reported no active speakers or headphones.
    pub no_output: bool,
    /// The engine process is up (false after it exits when idle or crashes).
    pub engine_alive: bool,
    /// One automatic restart per play when the engine dies mid-song.
    retried: bool,
    pub hold: Hold,
    /// While playing after an error or a resume: unless the engine reports the song by then, it
    /// has dropped it (checked by the tick).
    report_due: Option<Instant>,
    /// The last error the engine reported about the current song.
    last_error: Option<String>,
    /// The engine reported that no song can play (a fatal error): until the user plays
    /// something, nothing is sent by the app on its own (no warm-up, prefetch or restart), so a
    /// refused token cannot turn into a restart loop or repeated requests to Apple.
    halted: bool,
}

#[derive(Clone, Debug)]
pub struct Lyrics {
    pub catalog_id: String,
    /// Empty when the song has none.
    pub lines: Vec<LyricLine>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListRef {
    /// The search view's library results.
    Search,
    /// The search view's Apple Music section.
    Catalog,
    Songs,
    Album,
    Playlist,
}

/// A Warm is not re-sent sooner than this (the engine takes a few seconds to come up).
pub const WARM_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// A library song as the control protocol carries it.
pub fn song_info(s: &Song) -> prestissimo_protocol::control::SongInfo {
    prestissimo_protocol::control::SongInfo {
        catalog_id: s.catalog_id.clone(),
        name: s.name.clone(),
        artist: s.artist.clone(),
        album: s.album.clone(),
        duration_ms: s.duration_ms,
    }
}

pub struct App<C, E> {
    catalog: C,
    engine: E,
    pub(crate) view: View,
    pub(crate) search: SearchState,
    pub(crate) songs: SongsState,
    pub(crate) albums: Collection<Album>,
    pub(crate) playlists: Collection<Playlist>,
    pub(crate) queue: Queue,
    pub(crate) queue_cursor: Cursor,
    pub(crate) player: Player,
    /// Percent, 0..=100.
    pub(crate) volume: u8,
    pub(crate) show_lyrics: bool,
    pub(crate) lyrics: Option<Lyrics>,
    pub(crate) status: Option<String>,
    /// The status line holds a fatal engine error: background messages (a library sync, a
    /// media-key problem) do not replace it; the user's next key, media key or command does.
    status_sticky: bool,
    /// Visible list rows (from the terminal height).
    rows: usize,
    dirty: bool,
    quit: bool,
    last_prefetch: Option<Vec<String>>,
    /// The link's process generation when we last played: a change means a fresh engine process
    /// that has not seen our prefetch.
    engine_generation: u64,
    /// After Enter on the songs list the queue starts with the rows in memory; the rest of the
    /// library, from this offset, is appended once the frame is on screen.
    pending_fill: Option<usize>,
    rng: Rng,
    /// Background results (library sync, lyrics), drained by [`App::poll_inbox`].
    inbox: Option<crate::inbox::Inbox>,
    /// Starts a lyrics fetch off the UI thread; the result comes back through the inbox.
    lyrics_fetcher: Option<Box<dyn FnMut(String)>>,
    /// Asks for an Apple Music catalogue search (answered with Update::CatalogResults).
    catalog_search: Option<Box<dyn FnMut(String)>>,
    /// Opens Apple's sign-in window (answered with Update::SignInFinished).
    sign_in: Option<Box<dyn FnMut()>>,
    /// A sign-in window this app asked for is open.
    sign_in_open: bool,
    /// The user closed the sign-in window unsigned: not opened again until their next play.
    sign_in_declined: bool,
    lyrics_requested: Option<String>,
    /// Keep the engine warm: Warm it at startup and again on a key after it exited (off in tests,
    /// where command sequences are asserted exactly; `main` turns it on).
    auto_warm: bool,
    last_warm: Option<Instant>,
    /// Also prefetch the song under the cursor (on in `main`, off in tests).
    prefetch_highlight: bool,
}

impl<C: Catalog, E: EngineLink> App<C, E> {
    pub fn new(catalog: C, engine: E, saved: Saved) -> Self {
        let volume = (saved.volume.clamp(0.0, 1.0) * 100.0).round() as u8;
        let engine_generation = engine.generation();
        let mut app = App {
            catalog,
            engine,
            view: View::Search,
            search: SearchState::default(),
            songs: SongsState::default(),
            albums: Collection::default(),
            playlists: Collection::default(),
            queue: Queue::default(),
            queue_cursor: Cursor::default(),
            player: Player::default(),
            volume,
            show_lyrics: false,
            lyrics: None,
            status: None,
            status_sticky: false,
            rows: 20,
            dirty: true,
            quit: false,
            last_prefetch: None,
            engine_generation,
            pending_fill: None,
            rng: Rng::from_clock(),
            inbox: None,
            lyrics_fetcher: None,
            catalog_search: None,
            sign_in: None,
            sign_in_open: false,
            sign_in_declined: false,
            lyrics_requested: None,
            auto_warm: false,
            last_warm: None,
            prefetch_highlight: false,
        };
        // A stopped engine remembers this and applies it when it next starts.
        app.send(Command::SetVolume { volume: volume as f64 / 100.0 });
        app.switch_view(saved.view);
        // Starts on the lists, as the tab bar and the hint say: 1 to 5 switch views at once, and
        // `/` starts a search.
        app.search.focused = false;
        app
    }

    /// Keeps the engine warm from now on: warms it at once (Windows' protected-path warm-up takes
    /// seconds and is paid once per engine process, silently, at volume 0), and again on the next
    /// key after the engine exited.
    pub fn enable_auto_warm(&mut self) {
        self.auto_warm = true;
        self.maybe_warm();
    }

    /// Prefetches the song under the cursor too, so Enter on it plays like a skip to the next
    /// track. The engine waits until a song has stayed under the cursor a moment before
    /// preparing it, so scrolling costs nothing.
    pub fn enable_highlight_prefetch(&mut self) {
        self.prefetch_highlight = true;
        self.update_prefetch();
    }

    /// The playable song under the cursor in a song list (not the album or playlist pickers,
    /// and not the queue, whose upcoming songs are prefetched anyway).
    fn highlighted_id(&self) -> Option<String> {
        let (list, i) = match self.view {
            // Catalogue songs too: Enter on one starts like a library song.
            View::Search => self.search.target(self.search.cursor.selected)?,
            View::Songs => (ListRef::Songs, self.songs.cursor.selected),
            View::Albums => (ListRef::Album, self.albums.open.as_ref()?.cursor.selected),
            View::Playlists => (ListRef::Playlist, self.playlists.open.as_ref()?.cursor.selected),
            View::Queue => return None,
        };
        self.list_song(list, i)?.catalog_id.clone()
    }

    /// Warms a stopped engine, at most once per [`WARM_RETRY`], unless it reported that no song
    /// can play.
    fn maybe_warm(&mut self) {
        if !self.auto_warm || self.player.engine_alive || self.player.halted {
            return;
        }
        if self.last_warm.is_some_and(|t| t.elapsed() < WARM_RETRY) {
            return;
        }
        if let Some(id) = self.warm_candidate() {
            self.last_warm = Some(Instant::now());
            if self.send(Command::Warm { catalog_id: id }) {
                let generation = self.engine.generation();
                if generation != self.engine_generation {
                    // A fresh engine process: it has had no prefetch yet.
                    self.engine_generation = generation;
                    self.last_prefetch = None;
                }
            }
        }
    }

    /// The song to warm with: the current one, else the first playable song in the library.
    fn warm_candidate(&self) -> Option<String> {
        if let Some(id) = self.current_id() {
            return Some(id.to_string());
        }
        self.catalog.songs(0, 200).ok()?.into_iter().find_map(|s| s.catalog_id)
    }

    /// Background results arrive here (see [`crate::inbox`]).
    pub fn set_inbox(&mut self, inbox: crate::inbox::Inbox) {
        self.inbox = Some(inbox);
    }

    /// Called with a catalogue id whenever the lyrics pane needs lyrics it does not have; the
    /// fetch runs elsewhere and answers with [`crate::inbox::Update::Lyrics`].
    pub fn set_lyrics_fetcher(&mut self, fetch: impl FnMut(String) + 'static) {
        self.lyrics_fetcher = Some(Box::new(fetch));
    }

    /// Where catalogue searches go: the search runs elsewhere (off this thread) and answers with
    /// [`crate::inbox::Update::CatalogResults`] or `CatalogFailed`. Without it, search covers the
    /// library only.
    /// What opens Apple's sign-in window when the engine says the player is not signed in (no
    /// token, or Apple refused it). The window runs elsewhere and answers with
    /// [`crate::inbox::Update::SignInFinished`]. Without it the engine's message is shown instead.
    pub fn set_sign_in(&mut self, open: impl FnMut() + 'static) {
        self.sign_in = Some(Box::new(open));
    }

    /// Whether a sign-in window this app asked for is open.
    pub fn sign_in_open(&self) -> bool {
        self.sign_in_open
    }

    /// Catalogue albums for `query` arrived (SEARCH ALBUMS track fills it in).
    fn set_catalog_albums(&mut self, query: String, albums: Vec<Album>) {
        let _ = (query, albums);
    }

    /// A catalogue album's tracks arrived (SEARCH ALBUMS track fills it in).
    fn set_catalog_album_tracks(&mut self, album_id: String, songs: Vec<Song>) {
        let _ = (album_id, songs);
    }

    /// Autoplay's songs arrived (AUTOPLAY track fills it in).
    fn set_autoplay_songs(&mut self, seed: String, songs: Vec<Song>) {
        let _ = (seed, songs);
    }

    /// Apple's sign-in window closed: signed in, the song that stopped for it plays on.
    fn sign_in_finished(&mut self, finished: crate::signin::Finished) {
        use crate::signin::Finished;
        self.sign_in_open = false;
        self.dirty = true;
        match finished {
            Finished::SignedIn => {
                self.sign_in_declined = false;
                self.status = Some("Signed in to Apple Music.".into());
                self.status_sticky = false;
                if self.player.halted {
                    if self.player.state == PlayState::Paused && self.queue.current().is_some() {
                        // Space's path: plays the song on from where the sign-in stopped it.
                        self.toggle_pause();
                    } else {
                        self.player.halted = false;
                    }
                }
            }
            Finished::Declined => {
                self.sign_in_declined = true;
                self.status = Some("Not signed in to Apple Music: play something to sign in.".into());
                self.status_sticky = true;
            }
            Finished::Quiet => {}
            Finished::Failed(why) => {
                self.status = Some(why);
                self.status_sticky = true;
            }
        }
    }

    pub fn set_catalog_search(&mut self, search: impl FnMut(String) + 'static) {
        self.catalog_search = Some(Box::new(search));
        // A query already in the box gets its Apple Music section on the next pass.
        self.search.dirty |= crate::online::searchable(&self.search.query);
    }

    /// Whether search covers Apple Music's catalogue too (a catalogue search is hooked up).
    pub fn catalog_search_on(&self) -> bool {
        self.catalog_search.is_some()
    }

    /// The Apple Music section's songs (after dropping those among the library results).
    pub fn catalog_results(&self) -> &[Song] {
        &self.search.catalog.songs
    }

    /// Where the Apple Music section stands for the current query.
    pub fn catalog_state(&self) -> &CatalogState {
        &self.search.catalog.state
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

    /// Catalogue songs for `query` arrived. An answer for any query but the current one is
    /// ignored; songs already among the library results are dropped; the cursor stays where it
    /// is (or leaves the header when that is where it waited).
    fn set_catalog_results(&mut self, query: String, songs: Vec<Song>) {
        if !self.catalog_answer_is_current(&query) || self.search.catalog.state == CatalogState::Ready {
            // Stale, or the same answer again (from the worker's cache): nothing changes.
            return;
        }
        let rows = self.rows;
        let s = &mut self.search;
        s.catalog.raw = songs;
        s.catalog.state = CatalogState::Ready;
        s.filter_catalog();
        s.cursor.fit(s.row_count(), rows);
        s.step_off_header(true, rows);
        self.dirty = true;
        if self.prefetch_highlight {
            // The cursor may have moved onto the first catalogue song.
            self.update_prefetch();
        }
    }

    /// The catalogue search for `query` failed: the short reason shows in the section's header
    /// (not on the status line). Never replaces an answer already shown.
    fn catalog_search_failed(&mut self, query: String, message: String) {
        if !self.catalog_answer_is_current(&query) || self.search.catalog.state != CatalogState::Pending {
            return;
        }
        // One short line, whatever came in.
        let message: String = message.chars().map(|c| if c.is_control() { ' ' } else { c }).take(80).collect();
        self.search.catalog.state = CatalogState::Failed(message.trim().to_string());
        self.dirty = true;
    }

    pub(crate) fn inbox_ref(&self) -> Option<&crate::inbox::Inbox> {
        self.inbox.as_ref()
    }

    /// Applies background results and asks for lyrics the pane is waiting for. Cheap when
    /// nothing is queued; called once per loop pass.
    pub fn poll_inbox(&mut self) {
        while let Some(u) = self.inbox.as_ref().and_then(|i| i.try_recv()) {
            match u {
                crate::inbox::Update::LibraryChanged(msg) => {
                    self.invalidate_library();
                    self.background_status(msg);
                }
                crate::inbox::Update::Lyrics { catalog_id, lines } => self.set_lyrics(catalog_id, lines),
                crate::inbox::Update::Status(msg) => self.background_status(msg),
                crate::inbox::Update::CatalogResults { query, songs } => self.set_catalog_results(query, songs),
                crate::inbox::Update::CatalogFailed { query, message } => self.catalog_search_failed(query, message),
                crate::inbox::Update::SignInFinished(f) => self.sign_in_finished(f),
                crate::inbox::Update::CatalogAlbums { query, albums } => self.set_catalog_albums(query, albums),
                crate::inbox::Update::CatalogAlbumTracks { album_id, songs } => self.set_catalog_album_tracks(album_id, songs),
                crate::inbox::Update::AutoplaySongs { seed, songs } => self.set_autoplay_songs(seed, songs),
                crate::inbox::Update::MediaKey(key) => self.handle_media_key(key),
                crate::inbox::Update::Control { request, reply } => {
                    let answer = self.handle_control(request);
                    let _ = reply.send(answer);
                }
            }
        }
        let wanted = self.lyrics_wanted().map(str::to_owned);
        if wanted.is_some() && wanted != self.lyrics_requested {
            if let (Some(id), Some(fetch)) = (wanted.clone(), self.lyrics_fetcher.as_mut()) {
                fetch(id);
            }
            self.lyrics_requested = wanted;
        }
    }

    /// What is playing, for remote control and the Windows media overlay.
    pub fn now_playing(&self) -> Option<prestissimo_protocol::control::NowPlaying> {
        let song = self.queue.current()?;
        let state = match self.player.state {
            PlayState::Playing => "playing",
            PlayState::Paused => "paused",
            PlayState::Loading => "loading",
            PlayState::Stopped => "stopped",
        };
        Some(prestissimo_protocol::control::NowPlaying {
            song: song_info(song),
            state: state.into(),
            position: self.player.shown,
            duration: self.player.duration,
            volume_percent: self.volume,
        })
    }

    /// A media key or the Windows media overlay asked for this: PlayPause is Space (it also stops a
    /// load), Play and Pause never do each other's job, Stop keeps the queue, Next and Previous are
    /// n and p.
    pub fn handle_media_key(&mut self, key: crate::inbox::MediaKey) {
        use crate::inbox::MediaKey;
        // Like a key press: a long list still being queued is finished first, and the status
        // line makes way for whatever this key has to say.
        self.run_deferred();
        self.status_sticky = false;
        if self.status.take().is_some() {
            self.dirty = true;
        }
        let state = self.player.state;
        match key {
            // Exactly Space, Loading and Stopped included.
            MediaKey::PlayPause => self.toggle_pause(),
            // Windows sends Play or Pause for the one play/pause key, by what the overlay shows
            // (it shows a loading song as playing), so neither ever does the other's job: Play
            // never pauses, Pause never resumes or starts anything.
            MediaKey::Play => {
                if matches!(state, PlayState::Paused | PlayState::Stopped) {
                    self.toggle_pause();
                }
            }
            MediaKey::Pause => {
                // A loading song is about to play: pausing it stops the load, as Space does.
                if matches!(state, PlayState::Playing | PlayState::Loading) {
                    self.toggle_pause();
                }
            }
            MediaKey::Stop => {
                // As at the end of the queue: the queue stays, and Play starts the current song
                // again from the start.
                if state != PlayState::Stopped && self.send(Command::Stop) {
                    let p = &mut self.player;
                    p.state = PlayState::Stopped;
                    p.position = 0.0;
                    p.shown = 0.0;
                    p.at = None;
                    p.report_due = None;
                    p.last_error = None;
                    // Reports still in flight about the song are stale: an Ended must not
                    // advance the queue, a Playing must not bring it back.
                    p.hold = Hold::Released;
                    self.dirty = true;
                }
            }
            MediaKey::Next => self.next(),
            MediaKey::Previous => self.previous(),
        }
        self.maybe_warm();
        if self.prefetch_highlight {
            self.update_prefetch();
        }
    }

    /// Answers a remote-control request (prestissimo-mcp over the control pipe, see [`crate::control`]).
    /// Each command does what its key does; what it cannot do comes back as a short message.
    ///
    /// `Play { songs, start }` follows the protocol to the letter: the queue becomes every
    /// playable song of `songs`, in their order, and `songs[start]` plays (the next playable one
    /// when it cannot), started the way Enter starts a song. The songs before it stay in the
    /// queue, so Previous goes back to them. (Enter on a list differs only there: its queue starts
    /// at the chosen row.) With shuffle on, the rest of the queue is shuffled behind the playing
    /// song, as the shuffle key does; turning shuffle off restores the list's order.
    pub fn handle_control(&mut self, request: prestissimo_protocol::control::ControlRequest) -> prestissimo_protocol::control::ControlResponse {
        use prestissimo_protocol::control::{ControlRequest as Req, ControlResponse as Resp};
        // As before a key: a long list queued by Enter is completed first.
        self.run_deferred();
        match request {
            Req::NowPlaying => return Resp::NowPlaying { now: self.now_playing() },
            Req::Queue { limit } => return self.control_queue(limit),
            _ => {}
        }
        // A command clears the status line, as a key does, so an engine failure it causes is the
        // only "Engine:" message there afterwards.
        self.status_sticky = false;
        if self.status.take().is_some() {
            self.dirty = true;
        }
        let done = match request {
            Req::Play { songs, start } => self.control_play(songs, start),
            Req::Enqueue { songs, next } => self.control_enqueue(songs, next),
            Req::Pause => match self.player.state {
                PlayState::Playing | PlayState::Loading => {
                    self.toggle_pause();
                    Ok(())
                }
                PlayState::Paused => Ok(()),
                PlayState::Stopped => Err("nothing playing".to_string()),
            },
            Req::Resume => match self.player.state {
                PlayState::Paused | PlayState::Stopped => self.control_toggle(),
                PlayState::Playing | PlayState::Loading => Ok(()),
            },
            Req::TogglePause => self.control_toggle(),
            Req::Next => match self.queue.next_index(false) {
                Some(_) => {
                    self.next();
                    Ok(())
                }
                None if self.queue.is_empty() => Err("the queue is empty".to_string()),
                None => Err("end of the queue".to_string()),
            },
            Req::Previous => {
                if self.queue.current().is_none() {
                    Err("nothing playing".to_string())
                } else {
                    self.previous();
                    Ok(())
                }
            }
            Req::Seek { seconds } => self.control_seek(seconds),
            Req::SetVolume { percent } => {
                if percent > 100 {
                    Err("volume must be 0 to 100 percent".to_string())
                } else {
                    self.change_volume(percent as i16 - self.volume as i16);
                    Ok(())
                }
            }
            Req::NowPlaying | Req::Queue { .. } => Ok(()),
        };
        match done {
            Err(message) => Resp::Error { message },
            Ok(()) => match self.status.as_deref() {
                Some(s) if s.starts_with("Engine: ") => Resp::Error { message: s.to_string() },
                _ => Resp::Ok,
            },
        }
    }

    /// A control-protocol song as the queue holds it; None when it has no catalogue id to play.
    fn control_song(info: prestissimo_protocol::control::SongInfo) -> Option<Arc<Song>> {
        let catalog_id = info.catalog_id.filter(|id| !id.trim().is_empty())?;
        Some(Arc::new(Song {
            catalog_id: Some(catalog_id),
            name: info.name,
            artist: info.artist,
            album: info.album,
            duration_ms: info.duration_ms,
            ..Song::default()
        }))
    }

    /// Play (see [`App::handle_control`]): the queue becomes every playable song given, in order,
    /// and `songs[start]` (or the next playable song after it) plays.
    fn control_play(&mut self, songs: Vec<prestissimo_protocol::control::SongInfo>, start: usize) -> Result<(), String> {
        if start >= songs.len() && !songs.is_empty() {
            return Err(format!("start {start} is past the end of the list ({} songs)", songs.len()));
        }
        let playable = |s: &prestissimo_protocol::control::SongInfo| s.catalog_id.as_deref().is_some_and(|id| !id.trim().is_empty());
        // The playing song's place in the queue: the playable songs before it.
        let before = songs[..start.min(songs.len())].iter().filter(|s| playable(s)).count();
        let Some(first) = songs.iter().skip(start).find(|s| playable(s)) else {
            return Err(if before == 0 { "no playable songs".to_string() } else { format!("no playable song from start {start} on") });
        };
        let (id, duration_ms) = (first.catalog_id.clone().unwrap_or_default(), first.duration_ms);
        self.pending_fill = None;
        // Start the audio before building the queue, as Enter does.
        self.begin_play(id, duration_ms, None, true);
        // `control_song` keeps exactly the songs `playable` counts, so `before` indexes the queue.
        let queue: Vec<Arc<Song>> = songs.into_iter().filter_map(Self::control_song).collect();
        if before > 0 && self.queue.shuffle() {
            // Built in list order first, so that turning shuffle off restores it; then shuffled
            // around the playing song exactly as the shuffle key does.
            self.queue.replace(Vec::<Arc<Song>>::new(), &mut self.rng);
            self.queue.set_shuffle(false, &mut self.rng);
            self.queue.replace(queue, &mut self.rng);
            self.queue.jump(before);
            self.queue.set_shuffle(true, &mut self.rng);
        } else {
            // With `before` 0 this is Enter's queue exactly (shuffle keeps the first song first).
            self.queue.replace(queue, &mut self.rng);
            self.queue.jump(before);
        }
        self.queue_cursor.fit(self.queue.len(), self.rows);
        self.update_prefetch();
        self.dirty = true;
        Ok(())
    }

    /// Enqueue: like `A` (after the current song) or `a` (at the end) on these songs.
    fn control_enqueue(&mut self, songs: Vec<prestissimo_protocol::control::SongInfo>, next: bool) -> Result<(), String> {
        let songs: Vec<Arc<Song>> = songs.into_iter().filter_map(Self::control_song).collect();
        let what = match songs.as_slice() {
            [] => return Err("no playable songs".to_string()),
            [one] => format!("\"{}\"", one.name),
            many => format!("{} songs", many.len()),
        };
        if next {
            self.queue.insert_next(songs);
            self.status = Some(format!("Playing next: {what}"));
        } else {
            self.queue.add(songs);
            self.status = Some(format!("Added to the queue: {what}"));
        }
        self.queue_cursor.fit(self.queue.len(), self.rows);
        self.update_prefetch();
        self.dirty = true;
        Ok(())
    }

    /// Space, except that an empty queue is an error rather than a hint on the status line.
    fn control_toggle(&mut self) -> Result<(), String> {
        if self.player.state == PlayState::Stopped && self.queue.is_empty() {
            return Err("the queue is empty".to_string());
        }
        self.toggle_pause();
        Ok(())
    }

    /// Seek to an absolute position (clamped to the song), like the arrow keys do.
    fn control_seek(&mut self, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() {
            return Err("seconds must be a number".to_string());
        }
        match self.player.state {
            PlayState::Stopped => Err("nothing playing".to_string()),
            PlayState::Loading => Err("the song is still loading".to_string()),
            PlayState::Playing | PlayState::Paused => {
                self.seek_to(seconds);
                Ok(())
            }
        }
    }

    /// The queue from the current song on (from the start when nothing is current), at most `limit`.
    fn control_queue(&self, limit: usize) -> prestissimo_protocol::control::ControlResponse {
        let pos = self.queue.pos();
        let songs: Vec<prestissimo_protocol::control::SongInfo> =
            self.queue.entries().get(pos.unwrap_or(0)..).unwrap_or_default().iter().take(limit).map(|e| song_info(&e.song)).collect();
        let current = (pos.is_some() && !songs.is_empty()).then_some(0);
        prestissimo_protocol::control::ControlResponse::Queue { current, songs }
    }

    /// Pins the shuffle order (tests).
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.rng = Rng::new(seed);
        self
    }

    // ---- accessors ----

    pub fn view(&self) -> View {
        self.view
    }
    pub fn search_query(&self) -> &str {
        &self.search.query
    }
    pub fn search_focused(&self) -> bool {
        self.view == View::Search && self.search.focused
    }
    pub fn search_results(&self) -> &[Song] {
        &self.search.results
    }
    pub fn queue(&self) -> &Queue {
        &self.queue
    }
    pub fn player(&self) -> &Player {
        &self.player
    }
    pub fn volume_percent(&self) -> u8 {
        self.volume
    }
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }
    pub fn lyrics_shown(&self) -> bool {
        self.show_lyrics
    }
    pub fn engine(&self) -> &E {
        &self.engine
    }
    pub fn engine_mut(&mut self) -> &mut E {
        &mut self.engine
    }
    pub fn catalog(&self) -> &C {
        &self.catalog
    }
    pub fn rows(&self) -> usize {
        self.rows
    }
    pub fn should_quit(&self) -> bool {
        self.quit
    }
    /// True while playing: the loop then ticks at 4 Hz for the progress bar.
    pub fn wants_tick(&self) -> bool {
        self.player.state == PlayState::Playing
    }
    pub fn engine_alive(&self) -> bool {
        self.player.engine_alive
    }
    /// Whether anything visible changed since the last call.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }
    pub fn saved(&self) -> Saved {
        Saved { volume: self.volume as f64 / 100.0, view: self.view }
    }

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some(msg.into());
        self.status_sticky = false;
        self.dirty = true;
    }

    /// A message from a background job: shown unless a fatal engine error holds the line.
    fn background_status(&mut self, msg: String) {
        if !self.status_sticky {
            self.status = Some(msg);
            self.dirty = true;
        }
    }

    /// The library changed (a sync finished): reload lists when next shown.
    pub fn invalidate_library(&mut self) {
        self.songs.loaded = false;
        self.albums.loaded = false;
        self.playlists.loaded = false;
        let view = self.view;
        let focused = self.search.focused;
        self.switch_view(view);
        self.search.focused = focused;
        self.search.dirty = !self.search.query.is_empty();
    }

    /// The catalogue id whose lyrics the pane waits for, if any: the integration fetches them
    /// off the UI thread and hands them over with [`App::set_lyrics`].
    pub fn lyrics_wanted(&self) -> Option<&str> {
        if !self.show_lyrics {
            return None;
        }
        let id = self.current_id()?;
        match &self.lyrics {
            Some(l) if l.catalog_id == id => None,
            _ => Some(id),
        }
    }

    /// Lyrics for a song (empty `lines` when it has none); shown while it is the current song.
    pub fn set_lyrics(&mut self, catalog_id: String, lines: Vec<LyricLine>) {
        self.lyrics = Some(Lyrics { catalog_id, lines });
        self.dirty = true;
    }

    pub fn current_lyrics(&self) -> Option<&Lyrics> {
        let id = self.current_id()?;
        self.lyrics.as_ref().filter(|l| l.catalog_id == id)
    }

    fn current_id(&self) -> Option<&str> {
        self.queue.current().and_then(|s| s.catalog_id.as_deref())
    }

    /// Sizes lists for a terminal of this size.
    pub fn resize(&mut self, _width: u16, height: u16) {
        self.set_rows(crate::ui::list_rows(height));
    }

    pub fn set_rows(&mut self, rows: usize) {
        self.rows = rows.max(1);
        let rows = self.rows;
        self.search.cursor.fit(self.search.row_count(), rows);
        self.songs.cursor.fit(self.songs.total, rows);
        self.albums.cursor.fit(self.albums.items.len(), rows);
        if let Some(o) = &mut self.albums.open {
            o.cursor.fit(o.songs.len(), rows);
        }
        self.playlists.cursor.fit(self.playlists.items.len(), rows);
        if let Some(o) = &mut self.playlists.open {
            o.cursor.fit(o.songs.len(), rows);
        }
        self.queue_cursor.fit(self.queue.len(), rows);
        self.ensure_window();
        self.dirty = true;
    }

    /// Work deferred to once per batch of input, before drawing: the live search.
    pub fn prepare(&mut self) {
        if self.search.dirty {
            self.run_search();
            if self.prefetch_highlight {
                self.update_prefetch();
            }
        }
    }

    /// Whether [`App::run_deferred`] has work: the loop runs it right after drawing.
    pub fn has_deferred(&self) -> bool {
        self.pending_fill.is_some()
    }

    /// Work that waits until the frame is on screen: the rest of a long list after Enter. Any key
    /// or engine event finishes it first, so it is never observable as a partial queue.
    pub fn run_deferred(&mut self) {
        let Some(from) = self.pending_fill.take() else { return };
        match self.catalog.songs(from, self.songs.total.saturating_sub(from)) {
            Ok(rest) => self.queue.extend_list(rest.into_iter().filter(playable).map(Arc::new), &mut self.rng),
            Err(e) => self.status = Some(format!("Loading songs failed: {e:#}")),
        }
        self.queue_cursor.fit(self.queue.len(), self.rows);
        self.update_prefetch();
        self.dirty = true;
    }

    // ---- input ----

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.handle_key_inner(key);
        // Decided after the key: a key that started playback has woken the engine itself, so a
        // warm-up never precedes (or competes with) the user's choice.
        self.maybe_warm();
        if self.prefetch_highlight {
            self.update_prefetch();
        }
    }

    fn handle_key_inner(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        self.run_deferred();
        self.status_sticky = false;
        if self.status.take().is_some() {
            self.dirty = true;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && !alt && matches!(key.code, KeyCode::Char('c' | 'C')) {
            self.quit();
            return;
        }
        // Alt+1 to Alt+5 switch views from anywhere, even while typing a search (where plain digits
        // are text: "1999", "2 Chainz").
        if alt && !ctrl {
            if let KeyCode::Char(c @ '1'..='5') = key.code {
                self.switch_view(View::ALL[(c as u8 - b'1') as usize]);
                return;
            }
        }
        if self.search_focused() && self.edit_query(key.code, ctrl, alt) {
            self.dirty = true;
            return;
        }
        // Ctrl or Alt combinations are not bindings; both together is AltGr on Windows, which
        // some layouts need for `/`, `+` or `-`, so those count as plain characters.
        if ctrl != alt && matches!(key.code, KeyCode::Char(_)) {
            return;
        }
        // The keys below act on the result list as it stands: a query edited earlier in the same
        // batch of input (a paste, or typing ahead of a busy frame) is searched first, so Enter
        // never plays a result of the previous query.
        if self.search.dirty {
            self.run_search();
        }
        match key.code {
            KeyCode::Char('/') => self.focus_search(),
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('h') => self.back(),
            KeyCode::Enter => {
                // Enter that plays from the search box also leaves it, like a launcher: the next
                // keys (Space, n, p) control playback at once, and `/` returns to the query.
                let plays_from_box = self.search_focused() && self.search.song_at(self.search.cursor.selected).is_some_and(playable);
                self.activate();
                if plays_from_box {
                    self.search.focused = false;
                }
            }
            KeyCode::Char(' ') => self.toggle_pause(),
            KeyCode::Char('n') => self.next(),
            KeyCode::Char('p') => self.previous(),
            KeyCode::Left => self.seek_to(self.player.shown - SEEK_STEP),
            KeyCode::Right => self.seek_to(self.player.shown + SEEK_STEP),
            KeyCode::Char('+' | '=') => self.change_volume(VOLUME_STEP),
            KeyCode::Char('-' | '_') => self.change_volume(-VOLUME_STEP),
            KeyCode::Char('a') => self.enqueue(false),
            KeyCode::Char('A') => self.enqueue(true),
            KeyCode::Char('s') => self.toggle_shuffle(),
            KeyCode::Char('r') => self.cycle_repeat(),
            KeyCode::Char(c @ '1'..='5') => self.switch_view(View::ALL[(c as u8 - b'1') as usize]),
            KeyCode::Char('j') | KeyCode::Down => self.nav(Nav::Down),
            KeyCode::Char('k') | KeyCode::Up => self.nav(Nav::Up),
            KeyCode::PageDown => self.nav(Nav::PageDown),
            KeyCode::PageUp => self.nav(Nav::PageUp),
            KeyCode::Char('g') | KeyCode::Home => self.nav(Nav::Top),
            KeyCode::Char('G') | KeyCode::End => self.nav(Nav::Bottom),
            KeyCode::Char('l') => {
                self.show_lyrics = !self.show_lyrics;
                self.dirty = true;
            }
            KeyCode::Char('x') | KeyCode::Delete => self.remove_from_queue(),
            KeyCode::Char('q') => self.quit(),
            _ => {}
        }
    }

    /// Pasted text goes into the search box when it has focus. Only a terminal with bracketed paste
    /// delivers a paste as one event (the loop enables it outside Windows); the Windows console
    /// delivers a paste as key events, which [`App::handle_key`] keeps inside the box (a pasted
    /// Tab is a space there, not a way out).
    pub fn handle_paste(&mut self, text: &str) {
        if !self.search_focused() {
            return;
        }
        let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        self.search.query.insert_str(self.search.caret, &clean);
        self.search.caret += clean.len();
        self.search.dirty = true;
        self.dirty = true;
    }

    /// Keys for the focused search box; false when the key is not an editing key.
    fn edit_query(&mut self, code: KeyCode, ctrl: bool, alt: bool) -> bool {
        let s = &mut self.search;
        let prev = |s: &SearchState| s.query[..s.caret].chars().next_back().map_or(0, char::len_utf8);
        let next = |s: &SearchState| s.query[s.caret..].chars().next().map_or(0, char::len_utf8);
        match code {
            KeyCode::Esc => s.focused = false,
            KeyCode::Char('u' | 'U') if ctrl && !alt => {
                s.query.clear();
                s.caret = 0;
                s.dirty = true;
            }
            KeyCode::Char('w' | 'W') if ctrl && !alt => {
                let head = s.query[..s.caret].trim_end();
                // The cut starts after the last whitespace character, which may be several bytes
                // (an ideographic or no-break space).
                let cut = head.char_indices().rev().find(|(_, c)| c.is_whitespace()).map_or(0, |(i, c)| i + c.len_utf8());
                s.query.replace_range(cut..s.caret, "");
                s.caret = cut;
                s.dirty = true;
            }
            // Plain characters, and AltGr ones (reported as Ctrl+Alt on Windows).
            KeyCode::Char(c) if ctrl == alt => s.insert(c),
            // A Tab (from a pasted spreadsheet row, say) separates words like a space.
            KeyCode::Tab => s.insert(' '),
            KeyCode::Backspace => {
                let n = prev(s);
                if n > 0 {
                    s.caret -= n;
                    s.query.replace_range(s.caret..s.caret + n, "");
                    s.dirty = true;
                }
            }
            KeyCode::Delete => {
                let n = next(s);
                if n > 0 {
                    s.query.replace_range(s.caret..s.caret + n, "");
                    s.dirty = true;
                }
            }
            KeyCode::Left => s.caret -= prev(s),
            KeyCode::Right => s.caret += next(s),
            KeyCode::Home => s.caret = 0,
            KeyCode::End => s.caret = s.query.len(),
            _ => return false,
        }
        true
    }

    fn focus_search(&mut self) {
        self.view = View::Search;
        self.search.focused = true;
        self.search.caret = self.search.query.len();
        self.dirty = true;
    }

    fn run_search(&mut self) {
        let s = &mut self.search;
        s.dirty = false;
        s.cursor = Cursor::default();
        if s.query.trim().is_empty() {
            s.results.clear();
        } else {
            match self.catalog.search_local(&s.query, SEARCH_LIMIT) {
                Ok(results) => s.results = results,
                Err(e) => {
                    s.results.clear();
                    self.status = Some(format!("Search failed: {e:#}"));
                }
            }
        }
        self.refresh_catalog_section();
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
        let rows = self.rows;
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
            s.filter_catalog();
        }
        s.cursor.fit(s.row_count(), rows);
        s.step_off_header(true, rows);
    }

    fn switch_view(&mut self, view: View) {
        self.view = view;
        self.search.focused = false;
        match view {
            View::Search => {}
            View::Songs if !self.songs.loaded => self.load_songs(),
            View::Albums if !self.albums.loaded => self.load_albums(),
            View::Playlists if !self.playlists.loaded => self.load_playlists(),
            View::Queue => {
                if let Some(p) = self.queue.pos() {
                    self.queue_cursor.selected = p;
                }
                self.queue_cursor.fit(self.queue.len(), self.rows);
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn load_songs(&mut self) {
        match self.catalog.song_count() {
            Ok(n) => {
                let s = &mut self.songs;
                s.total = n;
                s.loaded = true;
                s.window.clear();
                s.offset = 0;
                s.cursor.fit(n, self.rows);
                self.ensure_window();
            }
            Err(e) => self.status = Some(format!("Loading songs failed: {e:#}")),
        }
    }

    /// Makes sure the visible rows of the songs list are in memory.
    fn ensure_window(&mut self) {
        let s = &mut self.songs;
        if s.total == 0 {
            s.window.clear();
            s.offset = 0;
            return;
        }
        let start = s.cursor.top.min(s.total);
        let end = (start + self.rows).min(s.total);
        if start >= s.offset && end <= s.offset + s.window.len() {
            return;
        }
        let from = start.saturating_sub(WINDOW_MARGIN);
        let to = end.saturating_add(WINDOW_MARGIN).min(s.total);
        match self.catalog.songs(from, to - from) {
            Ok(rows) => {
                s.offset = from;
                s.window = rows;
            }
            Err(e) => self.status = Some(format!("Loading songs failed: {e:#}")),
        }
    }

    fn load_albums(&mut self) {
        let mut all: Vec<Album> = Vec::new();
        loop {
            match self.catalog.albums(all.len(), ALBUM_PAGE) {
                Ok(page) => {
                    let n = page.len();
                    all.extend(page);
                    if n < ALBUM_PAGE || all.len() >= MAX_ALBUMS {
                        break;
                    }
                }
                Err(e) => {
                    self.status = Some(format!("Loading albums failed: {e:#}"));
                    break;
                }
            }
        }
        self.albums.items = all;
        self.albums.loaded = true;
        self.albums.open = None;
        self.albums.cursor.fit(self.albums.items.len(), self.rows);
    }

    fn load_playlists(&mut self) {
        match self.catalog.playlists() {
            Ok(p) => self.playlists.items = p,
            Err(e) => self.status = Some(format!("Loading playlists failed: {e:#}")),
        }
        self.playlists.loaded = true;
        self.playlists.open = None;
        self.playlists.cursor.fit(self.playlists.items.len(), self.rows);
    }

    fn back(&mut self) {
        let closed = match self.view {
            View::Albums => self.albums.open.take().is_some(),
            View::Playlists => self.playlists.open.take().is_some(),
            _ => false,
        };
        self.dirty |= closed;
    }

    fn nav(&mut self, nav: Nav) {
        let rows = self.rows;
        match self.view {
            View::Search => {
                // One list across both sections; the Apple Music header is stepped over in the
                // direction of travel.
                let s = &mut self.search;
                s.cursor.step(nav, s.row_count(), rows);
                s.step_off_header(matches!(nav, Nav::Down | Nav::PageDown | Nav::Top), rows);
            }
            View::Songs => {
                self.songs.cursor.step(nav, self.songs.total, rows);
                self.ensure_window();
            }
            View::Albums => match &mut self.albums.open {
                Some(o) => o.cursor.step(nav, o.songs.len(), rows),
                None => self.albums.cursor.step(nav, self.albums.items.len(), rows),
            },
            View::Playlists => match &mut self.playlists.open {
                Some(o) => o.cursor.step(nav, o.songs.len(), rows),
                None => self.playlists.cursor.step(nav, self.playlists.items.len(), rows),
            },
            View::Queue => self.queue_cursor.step(nav, self.queue.len(), rows),
        }
        self.dirty = true;
    }

    fn activate(&mut self) {
        match self.view {
            View::Search => {
                // Nothing on the Apple Music header (or an empty list).
                if let Some((list, i)) = self.search.target(self.search.cursor.selected) {
                    self.play_list(list, i);
                }
            }
            View::Songs => self.play_list(ListRef::Songs, self.songs.cursor.selected),
            View::Albums => match &self.albums.open {
                Some(o) => self.play_list(ListRef::Album, o.cursor.selected),
                None => self.open_album(),
            },
            View::Playlists => match &self.playlists.open {
                Some(o) => self.play_list(ListRef::Playlist, o.cursor.selected),
                None => self.open_playlist(),
            },
            View::Queue => {
                if self.queue.jump(self.queue_cursor.selected) {
                    self.start_current(None, true);
                    self.update_prefetch();
                }
            }
        }
    }

    fn open_album(&mut self) {
        let Some(album) = self.albums.items.get(self.albums.cursor.selected).cloned() else { return };
        match self.catalog.album_songs(&album) {
            Ok(songs) => self.albums.open = Some(Opened::new(album, songs)),
            Err(e) => self.status = Some(format!("Loading the album failed: {e:#}")),
        }
        self.dirty = true;
    }

    fn open_playlist(&mut self) {
        let Some(pl) = self.playlists.items.get(self.playlists.cursor.selected).cloned() else { return };
        match self.catalog.playlist_songs(&pl) {
            Ok(songs) => self.playlists.open = Some(Opened::new(pl, songs)),
            Err(e) => self.status = Some(format!("Loading the playlist failed: {e:#}")),
        }
        self.dirty = true;
    }

    fn list_song(&self, list: ListRef, i: usize) -> Option<&Song> {
        match list {
            ListRef::Search => self.search.results.get(i),
            ListRef::Catalog => self.search.catalog.songs.get(i),
            ListRef::Songs => self.songs.row(i),
            ListRef::Album => self.albums.open.as_ref()?.song(i),
            ListRef::Playlist => self.playlists.open.as_ref()?.song(i),
        }
    }

    /// The playable songs of a list from row `i` on (row `i` itself is playable). For the songs
    /// list that is the rows in memory; the rest of the library is queued by
    /// [`App::run_deferred`]. Opened albums and playlists share their songs: queueing a 50,000-song
    /// playlist copies pointers.
    fn playable_from(&mut self, list: ListRef, i: usize) -> Vec<Arc<Song>> {
        match list {
            ListRef::Search => copied_from(&self.search.results, i),
            // Its own section only: Enter on an Apple Music song queues the Apple Music songs.
            ListRef::Catalog => copied_from(&self.search.catalog.songs, i),
            ListRef::Album => shared_from(self.albums.open.as_ref(), i),
            ListRef::Playlist => shared_from(self.playlists.open.as_ref(), i),
            ListRef::Songs => {
                let s = &self.songs;
                let end = s.offset + s.window.len();
                if end < s.total {
                    self.pending_fill = Some(end);
                }
                copied_from(&s.window, i.saturating_sub(s.offset))
            }
        }
    }

    /// Enter on a song: it plays now and the queue becomes the list from that song on.
    fn play_list(&mut self, list: ListRef, i: usize) {
        let Some(song) = self.list_song(list, i) else { return };
        let Some(id) = song.catalog_id.clone() else {
            self.status = Some(format!("\"{}\" is not available to play", song.name));
            self.dirty = true;
            return;
        };
        let duration_ms = song.duration_ms;
        self.pending_fill = None;
        // Start the audio before building the queue: the engine works while we gather the rest.
        self.begin_play(id.clone(), duration_ms, None, true);
        let mut songs = self.playable_from(list, i);
        if songs.first().and_then(|s| s.catalog_id.as_deref()) != Some(id.as_str()) {
            if let Some(s) = self.list_song(list, i).cloned() {
                songs.insert(0, Arc::new(s));
            }
        }
        self.queue.replace(songs, &mut self.rng);
        self.queue_cursor.fit(self.queue.len(), self.rows);
        self.update_prefetch();
        self.dirty = true;
    }

    // ---- playback ----

    fn send(&mut self, cmd: Command) -> bool {
        match self.engine.send(cmd) {
            Ok(()) => true,
            Err(e) => {
                self.status = Some(format!("Engine: {e:#}"));
                self.dirty = true;
                false
            }
        }
    }

    fn begin_play(&mut self, catalog_id: String, duration_ms: u32, from: Option<f64>, fresh: bool) {
        let p = &mut self.player;
        p.state = PlayState::Loading;
        p.position = from.unwrap_or(0.0);
        p.shown = p.position;
        p.duration = duration_ms as f64 / 1000.0;
        p.at = None;
        p.hold = Hold::Held;
        p.report_due = None;
        p.last_error = None;
        if fresh {
            p.retried = false;
        }
        // A Play while halted is the user's (the app makes no restart or advance of its own then,
        // and the halted song's reports are stale): the app may act on its own again.
        p.halted = false;
        // The user's play may open the sign-in window again after they closed one.
        self.sign_in_declined = false;
        if self.send(Command::Play { catalog_id, position: from }) {
            self.player.engine_alive = true;
            let generation = self.engine.generation();
            if generation != self.engine_generation {
                // A fresh engine process (the old one may have exited unseen): it has had no
                // prefetch yet, so the next update_prefetch sends one whatever we sent before.
                self.engine_generation = generation;
                self.last_prefetch = None;
            }
        } else {
            self.player.state = PlayState::Stopped;
            self.player.engine_alive = false;
        }
        self.dirty = true;
    }

    /// Plays the queue's current song from `from` seconds (the start when None).
    fn start_current(&mut self, from: Option<f64>, fresh: bool) {
        let Some(song) = self.queue.current() else { return };
        let (Some(id), ms) = (song.catalog_id.clone(), song.duration_ms) else { return };
        self.begin_play(id, ms, from, fresh);
    }

    /// Tells the engine which songs come next, when that set changed.
    fn update_prefetch(&mut self) {
        if !self.player.engine_alive || self.player.halted {
            // A stopped engine would drop it; sent after the next Play instead. A halted one
            // cannot prepare anything (and would ask Apple in vain).
            return;
        }
        let mut ids = self.queue.upcoming_ids(PREFETCH_AHEAD);
        if self.prefetch_highlight {
            if let Some(h) = self.highlighted_id() {
                if !ids.contains(&h) && self.current_id() != Some(h.as_str()) {
                    // Nothing playing: the highlighted song is what Enter will play, so it goes
                    // first (the engine pre-builds the first one). Otherwise the queue's next
                    // song stays first, for the gapless hand-over.
                    if self.player.state == PlayState::Stopped {
                        ids.insert(0, h);
                    } else {
                        ids.push(h);
                    }
                }
            }
        }
        if self.last_prefetch.as_ref() == Some(&ids) {
            return;
        }
        if self.send(Command::Prefetch { catalog_ids: ids.clone() }) {
            self.last_prefetch = Some(ids);
        }
    }

    fn toggle_pause(&mut self) {
        match self.player.state {
            PlayState::Playing => {
                if self.send(Command::Pause) {
                    let p = &mut self.player;
                    p.position = p.shown;
                    p.at = None;
                    p.state = PlayState::Paused;
                    p.report_due = None;
                }
            }
            PlayState::Loading => {
                // The engine ignores Pause until the song has started, and pausing it the moment
                // it starts would let a blip of audio out: stop the load instead, and play from
                // here on resume.
                if self.send(Command::Stop) {
                    let p = &mut self.player;
                    p.position = p.shown;
                    p.at = None;
                    p.state = PlayState::Paused;
                    p.hold = Hold::Released;
                    p.report_due = None;
                }
            }
            PlayState::Paused if self.player.engine_alive && self.player.hold == Hold::Held => {
                if self.send(Command::Resume) {
                    let now = Instant::now();
                    let p = &mut self.player;
                    p.state = PlayState::Playing;
                    p.at = Some(now);
                    // An engine that lost the song ignores Resume: the tick notices the silence.
                    p.report_due = Some(now + RESUME_GRACE);
                }
            }
            PlayState::Paused => {
                // The engine exited while paused (it does when idle), or holds no track for the
                // song (stopped while loading, or lost): start it where we were.
                let pos = self.player.position;
                self.start_current((pos > 0.0).then_some(pos), true);
                self.update_prefetch();
            }
            PlayState::Stopped => {
                if self.queue.current().is_none() && !self.queue.advance(false) {
                    self.status = Some("The queue is empty: pick a song and press Enter".into());
                } else {
                    self.start_current(None, true);
                    self.update_prefetch();
                }
            }
        }
        self.dirty = true;
    }

    fn next(&mut self) {
        if self.queue.advance(false) {
            self.start_current(None, true);
            self.update_prefetch();
        } else if !self.queue.is_empty() {
            self.status = Some("End of the queue".into());
        }
        self.dirty = true;
    }

    fn previous(&mut self) {
        let active = matches!(self.player.state, PlayState::Playing | PlayState::Paused | PlayState::Loading);
        if active && self.player.shown > RESTART_AFTER {
            self.restart_current();
        } else if self.queue.retreat() {
            self.start_current(None, true);
            self.update_prefetch();
        } else if active {
            self.restart_current();
        } else if self.queue.current().is_some() {
            self.start_current(None, true);
            self.update_prefetch();
        }
        self.dirty = true;
    }

    /// Back to the start of the current song.
    fn restart_current(&mut self) {
        if self.player.state == PlayState::Loading {
            // Nothing to seek in yet (a resume from later in the song, say): ask for it from 0.
            self.start_current(None, true);
            self.update_prefetch();
        } else {
            self.seek_to(0.0);
        }
    }

    fn seek_to(&mut self, target: f64) {
        let p = &self.player;
        if !matches!(p.state, PlayState::Playing | PlayState::Paused) {
            return;
        }
        let max = if p.duration > 0.0 { p.duration } else { f64::MAX };
        let target = target.clamp(0.0, max);
        // Without a track in the engine the position is just remembered: resuming plays from it.
        if p.engine_alive && p.hold == Hold::Held && !self.send(Command::Seek { position: target }) {
            return;
        }
        let p = &mut self.player;
        p.position = target;
        p.shown = target;
        if p.state == PlayState::Playing {
            p.at = Some(Instant::now());
        }
        self.dirty = true;
    }

    fn change_volume(&mut self, delta: i16) {
        let v = (self.volume as i16 + delta).clamp(0, 100) as u8;
        if v == self.volume {
            return;
        }
        self.volume = v;
        self.send(Command::SetVolume { volume: v as f64 / 100.0 });
        self.dirty = true;
    }

    /// What `a` and `A` act on: the playable songs of the selection (the selected song, or every
    /// song of the selected album or playlist); None when there is no selection.
    fn selection_for_queue(&mut self) -> Option<Vec<Arc<Song>>> {
        let one = |s: Option<&Song>| s.map(|s| if playable(s) { vec![Arc::new(s.clone())] } else { Vec::new() });
        let shared = |s: Option<&Arc<Song>>| s.map(|s| if playable(s) { vec![s.clone()] } else { Vec::new() });
        let all = |songs: Vec<Song>| -> Vec<Arc<Song>> { songs.into_iter().filter(playable).map(Arc::new).collect() };
        match self.view {
            View::Search => one(self.search.song_at(self.search.cursor.selected)),
            View::Songs => one(self.songs.row(self.songs.cursor.selected)),
            View::Albums => match &self.albums.open {
                Some(o) => shared(o.songs.get(o.cursor.selected)),
                None => {
                    let album = self.albums.items.get(self.albums.cursor.selected)?;
                    self.catalog.album_songs(album).map(all).map_err(|e| self.status = Some(format!("{e:#}"))).ok()
                }
            },
            View::Playlists => match &self.playlists.open {
                Some(o) => shared(o.songs.get(o.cursor.selected)),
                None => {
                    let pl = self.playlists.items.get(self.playlists.cursor.selected)?;
                    self.catalog.playlist_songs(pl).map(all).map_err(|e| self.status = Some(format!("{e:#}"))).ok()
                }
            },
            View::Queue => None,
        }
    }

    fn enqueue(&mut self, next: bool) {
        let Some(songs) = self.selection_for_queue() else { return };
        self.dirty = true;
        if songs.is_empty() {
            self.status = Some("Not available to play".into());
            return;
        }
        let what = match songs.as_slice() {
            [one] => format!("\"{}\"", one.name),
            many => format!("{} songs", many.len()),
        };
        if next {
            self.queue.insert_next(songs);
            self.status = Some(format!("Playing next: {what}"));
        } else {
            self.queue.add(songs);
            self.status = Some(format!("Added to the queue: {what}"));
        }
        self.queue_cursor.fit(self.queue.len(), self.rows);
        self.update_prefetch();
    }

    fn remove_from_queue(&mut self) {
        if self.view != View::Queue || self.queue.is_empty() {
            return;
        }
        if self.queue.remove(self.queue_cursor.selected) {
            self.queue_cursor.fit(self.queue.len(), self.rows);
            self.update_prefetch();
        } else {
            self.status = Some("The playing song stays in the queue".into());
        }
        self.dirty = true;
    }

    fn toggle_shuffle(&mut self) {
        let on = !self.queue.shuffle();
        self.queue.set_shuffle(on, &mut self.rng);
        if let Some(p) = self.queue.pos() {
            self.queue_cursor.selected = p;
        }
        self.queue_cursor.fit(self.queue.len(), self.rows);
        self.update_prefetch();
        self.dirty = true;
    }

    fn cycle_repeat(&mut self) {
        self.queue.cycle_repeat();
        self.update_prefetch();
        self.dirty = true;
    }

    fn quit(&mut self) {
        if !self.quit {
            self.send(Command::Shutdown);
            self.quit = true;
        }
    }

    // ---- engine events ----

    /// Applies every event the engine has sent; true if there were any.
    pub fn poll_engine(&mut self) -> bool {
        let mut any = false;
        while let Some(ev) = self.engine.try_recv() {
            self.on_engine_event(ev);
            any = true;
        }
        any
    }

    fn is_current(&self, id: &str) -> bool {
        self.current_id() == Some(id)
    }

    /// Whether a report about this song is news: it is the current song and we did not stop it
    /// (reports still in flight from before a Stop are stale).
    fn reports_for(&self, id: &str) -> bool {
        self.is_current(id) && self.player.hold != Hold::Released
    }

    pub fn on_engine_event(&mut self, ev: Event) {
        self.on_engine_event_at(ev, Instant::now());
    }

    /// [`App::on_engine_event`] as of `now` (tests pin the clock with it).
    pub fn on_engine_event_at(&mut self, ev: Event, now: Instant) {
        self.run_deferred();
        match ev {
            Event::Ready { .. } => {
                self.player.engine_alive = true;
                return;
            }
            Event::Prefetched { .. } => return,
            Event::Warmed { .. } => {
                self.player.engine_alive = true;
                return;
            }
            // Events about a song we already moved away from are stale.
            Event::Loading { catalog_id } => {
                if !self.reports_for(&catalog_id) {
                    return;
                }
                if self.player.state != PlayState::Paused {
                    self.player.state = PlayState::Loading;
                }
            }
            Event::Playing { catalog_id, position, duration, .. } => {
                if !self.reports_for(&catalog_id) {
                    return;
                }
                let p = &mut self.player;
                p.state = PlayState::Playing;
                p.position = position;
                p.shown = position;
                if duration > 0.0 {
                    p.duration = duration;
                }
                p.at = Some(now);
                p.no_output = false;
                p.engine_alive = true;
                p.hold = Hold::Held;
                p.report_due = None;
            }
            Event::Paused { catalog_id, position } => {
                if !self.reports_for(&catalog_id) {
                    return;
                }
                let p = &mut self.player;
                p.state = PlayState::Paused;
                p.position = position;
                p.shown = position;
                p.at = None;
                p.hold = Hold::Held;
                p.report_due = None;
            }
            Event::Position { catalog_id, position, duration } => {
                if !self.reports_for(&catalog_id) {
                    return;
                }
                let p = &mut self.player;
                p.position = position;
                p.shown = position;
                if duration > 0.0 {
                    p.duration = duration;
                }
                p.at = Some(now);
                p.no_output = false;
                p.report_due = None;
                if p.hold == Hold::Lost {
                    // Taken for lost, but it is still playing (positions come only while it plays).
                    p.hold = Hold::Held;
                    p.state = PlayState::Playing;
                    self.status = None;
                }
            }
            Event::Ended { catalog_id } => {
                if !self.reports_for(&catalog_id) {
                    return;
                }
                if self.queue.advance(true) {
                    self.start_current(None, true);
                    self.update_prefetch();
                } else {
                    let p = &mut self.player;
                    p.state = PlayState::Stopped;
                    p.position = 0.0;
                    p.shown = 0.0;
                    p.at = None;
                    p.report_due = None;
                }
            }
            Event::NoOutputDevice => self.player.no_output = true,
            Event::Error { message, fatal: true, .. } => {
                // No song can play (Apple refused the sign-in token, or PlayReady is missing),
                // whichever song the engine found it out on. Playback stops where it is, the
                // engine's words stay on the status line until the user acts, and nothing more
                // goes to the engine by itself until the user plays something (see `halted`).
                // Not signed in (no token, or Apple refused it): Apple's sign-in window opens by
                // itself, once, unless the user just closed one (then their next play opens it).
                let sign_in = prestissimo_protocol::needs_sign_in(&message) && self.sign_in.is_some();
                self.status = Some(if !sign_in {
                    message
                } else if self.sign_in_open {
                    "Apple Music needs you to sign in: Apple's sign-in window is open.".into()
                } else if self.sign_in_declined {
                    "Not signed in to Apple Music: play something to sign in.".into()
                } else {
                    self.sign_in_open = true;
                    if let Some(open) = self.sign_in.as_mut() {
                        open();
                    }
                    "Apple Music needs you to sign in: Apple's sign-in window is open.".into()
                });
                self.status_sticky = true;
                self.last_prefetch = None;
                let p = &mut self.player;
                p.halted = true;
                if matches!(p.state, PlayState::Loading | PlayState::Playing) {
                    p.state = PlayState::Paused;
                    p.position = p.shown;
                }
                p.at = None;
                p.report_due = None;
                p.last_error = None;
                // The engine is going: its reports still in flight are stale (an Ended must not
                // advance the queue), and Space plays the song again from where it stopped.
                p.hold = Hold::Released;
            }
            Event::Error { catalog_id, message, .. } => {
                if catalog_id.as_deref().is_some_and(|id| !self.is_current(id)) {
                    // A failed prefetch: the song gets another chance when it plays.
                    return;
                }
                self.status = Some(format!("Playback error: {message}"));
                let p = &mut self.player;
                match p.state {
                    PlayState::Loading => p.state = PlayState::Stopped,
                    PlayState::Playing if p.hold == Hold::Held => {
                        // The protocol does not say whether the song survived (a failed seek is
                        // harmless; a media error drops the song): positions keep coming if it
                        // did. The tick checks.
                        p.report_due = Some(now + ERROR_GRACE);
                        p.last_error = Some(message);
                    }
                    _ => {}
                }
            }
            Event::Exiting { reason } => {
                self.player.engine_alive = false;
                self.last_prefetch = None;
                let p = &mut self.player;
                // Restart a song the engine was busy with when it went away (or that was idling
                // out as we sent Play), but not one it fell silent on long ago: that song was
                // already gone, and starting it now would surprise the listener. An engine the
                // link killed as hung went silent only a watchdog limit ago, mid-song: restarted
                // too. Never after a fatal error: no song can play until the user acts.
                let busy = match p.state {
                    PlayState::Loading => true,
                    PlayState::Playing => {
                        reason == crate::engine::HUNG || p.at.is_some_and(|at| now.saturating_duration_since(at) < RETRY_WINDOW)
                    }
                    _ => false,
                };
                if busy && !p.retried && !p.halted {
                    let pos = p.shown;
                    p.retried = true;
                    self.start_current((pos > 0.5).then_some(pos), false);
                    self.update_prefetch();
                } else if matches!(p.state, PlayState::Loading | PlayState::Playing) {
                    p.state = PlayState::Paused;
                    p.position = p.shown;
                    p.at = None;
                    p.report_due = None;
                    self.status = Some(format!("The engine stopped ({reason}): press space to resume"));
                }
            }
        }
        self.dirty = true;
    }

    /// The 4 Hz tick while playing: moves the progress bar between engine reports, and notices
    /// an engine that went quiet about the song after an error or a resume.
    pub fn on_tick(&mut self, now: Instant) {
        let p = &mut self.player;
        if p.state != PlayState::Playing {
            return;
        }
        if p.report_due.is_some_and(|due| now >= due) {
            // The engine dropped the song (a media error, or a resume it could not honour): stay
            // where the engine last had it (the bar may have run up to a second past that), and
            // stop ticking. Space plays it again from there.
            p.report_due = None;
            p.state = PlayState::Paused;
            p.shown = p.position;
            p.at = None;
            p.hold = Hold::Lost;
            self.status = Some(match p.last_error.take() {
                Some(e) => format!("Playback stopped ({e}): press space to play from here"),
                None => "Playback stopped: press space to play from here".into(),
            });
            self.dirty = true;
            return;
        }
        let Some(at) = p.at else { return };
        let ahead = now.saturating_duration_since(at).as_secs_f64().min(MAX_INTERPOLATION);
        let mut shown = p.position + ahead;
        if p.duration > 0.0 {
            shown = shown.min(p.duration);
        }
        if shown != p.shown {
            p.shown = shown;
            self.dirty = true;
        }
    }

    pub fn repeat(&self) -> Repeat {
        self.queue.repeat()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FakeCatalog;
    use crate::engine::RecordingEngine;
    use std::time::Duration;

    type TestApp = App<FakeCatalog, RecordingEngine>;

    fn song(i: usize, playable: bool) -> Song {
        Song {
            catalog_id: playable.then(|| format!("c{i}")),
            library_id: Some(format!("i.{i}")),
            name: format!("Song {i:03}"),
            artist: format!("Artist {}", i % 3),
            album: format!("Album {}", i / 4),
            album_artist: Some(format!("Artist {}", i / 4)),
            duration_ms: 200_000,
            track_number: Some((i % 4) as u32 + 1),
            ..Song::default()
        }
    }

    fn app_with(songs: Vec<Song>) -> TestApp {
        let mut app = App::new(FakeCatalog::new(songs), RecordingEngine::default(), Saved::default()).with_seed(11);
        app.set_rows(10);
        app.engine_mut().take_sent();
        // Into the search box, as a user starting a search does (the app starts on the lists).
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        app.prepare();
        app
    }

    fn app(n: usize) -> TestApp {
        app_with((0..n).map(|i| song(i, true)).collect())
    }

    fn key(app: &mut TestApp, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        app.prepare();
    }

    fn ch(app: &mut TestApp, c: char) {
        key(app, KeyCode::Char(c));
    }

    fn typed(app: &mut TestApp, s: &str) {
        for c in s.chars() {
            ch(app, c);
        }
    }

    fn sent(app: &mut TestApp) -> Vec<Command> {
        app.engine_mut().take_sent()
    }

    fn cur(app: &TestApp) -> String {
        app.queue().current().and_then(|s| s.catalog_id.clone()).unwrap_or_default()
    }

    fn play(id: &str) -> Command {
        Command::Play { catalog_id: id.into(), position: None }
    }

    fn prefetch(ids: &[&str]) -> Command {
        Command::Prefetch { catalog_ids: ids.iter().map(|s| s.to_string()).collect() }
    }

    fn playing(app: &mut TestApp, id: &str, pos: f64) {
        app.on_engine_event(Event::Playing { catalog_id: id.into(), position: pos, duration: 200.0, first_audio_ms: Some(80) });
    }

    /// Leaves the search box, which has focus at startup.
    fn unfocus(app: &mut TestApp) {
        if app.search_focused() {
            key(app, KeyCode::Esc);
        }
    }

    /// Songs view, Enter on row `i`.
    fn play_songs_from(app: &mut TestApp, i: usize) {
        unfocus(app);
        ch(app, '2');
        ch(app, 'g');
        for _ in 0..i {
            ch(app, 'j');
        }
        key(app, KeyCode::Enter);
    }

    #[test]
    fn starts_in_search_with_focus_and_sends_the_saved_volume() {
        let mut a = App::new(
            FakeCatalog::empty(),
            RecordingEngine::default(),
            Saved { volume: 0.3, view: View::Search },
        );
        assert_eq!(a.view(), View::Search);
        assert!(!a.search_focused(), "starts on the lists: digits switch views, / starts a search");
        assert_eq!(a.engine_mut().take_sent(), vec![Command::SetVolume { volume: 0.3 }]);
    }

    #[test]
    fn digits_switch_views_at_once_and_alt_digits_switch_even_while_typing() {
        let mut a = App::new(FakeCatalog::new((0..30).map(|i| song(i, true)).collect()), RecordingEngine::default(), Saved::default());
        a.set_rows(10);
        // Straight after the start, as the tab bar says.
        for (c, v) in [('2', View::Songs), ('3', View::Albums), ('4', View::Playlists), ('5', View::Queue), ('1', View::Search)] {
            a.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            a.prepare();
            assert_eq!(a.view(), v, "{c}");
        }
        assert_eq!(a.search_query(), "", "no digit went into the search box");
        // `/` starts a search; digits are text there.
        a.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for c in "2 song".chars() {
            a.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        a.prepare();
        assert_eq!(a.search_query(), "2 song");
        // Alt+digit switches views from inside the box, and the query stays.
        a.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
        a.prepare();
        assert_eq!(a.view(), View::Albums);
        a.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT));
        a.prepare();
        assert_eq!(a.view(), View::Search);
        assert_eq!(a.search_query(), "2 song");
    }

    #[test]
    fn search_is_live_and_esc_leaves_the_box() {
        let mut a = app(30);
        typed(&mut a, "song 01");
        assert_eq!(a.search_query(), "song 01");
        let names: Vec<_> = a.search_results().iter().map(|s| s.name.clone()).collect();
        let want: Vec<_> = [1].into_iter().chain(10..20).map(|i| format!("Song {i:03}")).collect();
        assert_eq!(names, want, "every word matches somewhere, as a substring");
        // Keys that are bindings elsewhere are text while the box has focus.
        typed(&mut a, "q2");
        assert!(!a.should_quit());
        assert_eq!(a.view(), View::Search);
        assert!(a.search_results().is_empty());
        key(&mut a, KeyCode::Backspace);
        key(&mut a, KeyCode::Backspace);
        assert_eq!(a.search_results().len(), 11);
        key(&mut a, KeyCode::Esc);
        assert!(!a.search_focused());
        assert_eq!(a.search_query(), "song 01", "Esc keeps the query and results");
        ch(&mut a, 'j');
        assert_eq!(a.search.cursor.selected, 1, "j navigates once the box lost focus");
        ch(&mut a, '/');
        assert!(a.search_focused());
        ch(&mut a, 'x');
        assert_eq!(a.search_query(), "song 01x");
        ch(&mut a, '3');
        assert_eq!(a.search_query(), "song 01x3");
        key(&mut a, KeyCode::Esc);
        ch(&mut a, '3');
        assert_eq!(a.view(), View::Albums);
        ch(&mut a, '1');
        assert_eq!(a.view(), View::Search);
        assert!(!a.search_focused(), "switching with a digit does not grab the keyboard");
    }

    #[test]
    fn search_box_edits_at_the_caret() {
        let mut a = app(3);
        typed(&mut a, "sóng");
        key(&mut a, KeyCode::Left);
        key(&mut a, KeyCode::Left);
        key(&mut a, KeyCode::Backspace);
        assert_eq!(a.search_query(), "sng");
        key(&mut a, KeyCode::Delete);
        assert_eq!(a.search_query(), "sg");
        key(&mut a, KeyCode::End);
        ch(&mut a, ' ');
        ch(&mut a, 'x');
        a.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(a.search_query(), "sg ");
        a.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(a.search_query(), "");
        a.handle_paste("song\n001");
        a.prepare();
        assert_eq!(a.search_query(), "song 001");
        assert_eq!(a.search_results().len(), 1);
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// Keys of one input batch: no search runs between them (the loop runs it once per batch).
    fn batch(app: &mut TestApp, codes: impl IntoIterator<Item = KeyCode>) {
        for code in codes {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
    }

    #[test]
    fn ctrl_w_cuts_after_a_multibyte_space_without_panicking() {
        let mut a = app(3);
        // U+3000 is what a Japanese IME types for Space; U+00A0 comes with text copied from the web.
        for (text, want) in [
            ("foo\u{3000}bar", "foo\u{3000}"),
            ("foo\u{a0}bar", "foo\u{a0}"),
            ("ab\u{3000}\u{3000}", ""),
            ("\u{3000}x", "\u{3000}"),
            ("x\u{2003}y \u{a0}z", "x\u{2003}y \u{a0}"),
        ] {
            a.handle_key(ctrl('u'));
            typed(&mut a, text);
            a.handle_key(ctrl('w'));
            assert_eq!(a.search_query(), want, "{text:?}");
            assert_eq!(a.search.caret, want.len());
        }
        // With the caret just after the wide space, the word before it goes.
        a.handle_key(ctrl('u'));
        typed(&mut a, "foo\u{3000}bar");
        for _ in 0..3 {
            key(&mut a, KeyCode::Left);
        }
        a.handle_key(ctrl('w'));
        assert_eq!(a.search_query(), "bar");
        assert_eq!(a.search.caret, 0);
    }

    #[test]
    fn enter_and_arrows_in_the_same_batch_as_typing_act_on_the_new_results() {
        let mut a = app(30);
        batch(&mut a, "song 01".chars().map(KeyCode::Char).chain([KeyCode::Down, KeyCode::Enter]));
        a.prepare();
        assert_eq!(cur(&a), "c10", "Down then Enter on the results of the query typed in the batch");
        assert_eq!(a.search.cursor.selected, 1);

        // Results of an earlier query are on screen; the batch edits it and presses Enter.
        let mut b = app(30);
        typed(&mut b, "song 00");
        assert_eq!(b.search_results()[0].name, "Song 000");
        batch(&mut b, [KeyCode::Backspace, KeyCode::Char('2'), KeyCode::Enter]);
        b.prepare();
        assert_eq!(b.search_query(), "song 02");
        assert_eq!(cur(&b), "c2", "never a result of the previous query");
        assert_eq!(sent(&mut b)[0], play("c2"));
    }

    #[test]
    fn enter_that_plays_from_the_search_box_leaves_it_so_playback_keys_work_at_once() {
        let mut a = app(30);
        typed(&mut a, "song");
        assert!(a.search_focused());
        key(&mut a, KeyCode::Enter);
        assert!(!a.search_focused(), "playing a result leaves the box");
        let first = a.queue().current().and_then(|s| s.catalog_id.clone());
        assert!(first.is_some());
        let _ = sent(&mut a);
        // n is the next song now, not a letter for the query.
        key(&mut a, KeyCode::Char('n'));
        assert_eq!(a.search_query(), "song");
        assert_ne!(a.queue().current().and_then(|s| s.catalog_id.clone()), first);
        assert!(sent(&mut a).iter().any(|c| matches!(c, Command::Play { .. })));
        // `/` goes back to the query as it was.
        key(&mut a, KeyCode::Char('/'));
        assert!(a.search_focused());
        assert_eq!(a.search_query(), "song");
        // Enter with no results stays in the box (nothing played).
        typed(&mut a, " zzqx");
        assert!(a.search_results().is_empty());
        key(&mut a, KeyCode::Enter);
        assert!(a.search_focused(), "nothing played: still typing");
    }

    #[test]
    fn a_tab_in_the_search_box_is_a_space_so_a_pasted_row_stays_text() {
        let mut a = app(30);
        // On Windows a paste arrives as keys: "song<Tab>01 rsq" from a spreadsheet row.
        typed(&mut a, "song");
        key(&mut a, KeyCode::Tab);
        typed(&mut a, "01 rsq");
        assert!(a.search_focused());
        assert_eq!(a.search_query(), "song 01 rsq");
        assert!(!a.should_quit());
        assert!(!a.queue().shuffle());
        assert_eq!(a.repeat(), Repeat::Off);
        key(&mut a, KeyCode::Esc);
        assert!(!a.search_focused(), "Esc still leaves the box");
    }

    #[test]
    fn enter_plays_and_queues_the_rest_of_the_list_then_prefetches() {
        let mut a = app(10);
        play_songs_from(&mut a, 3);
        assert_eq!(cur(&a), "c3");
        assert_eq!(a.queue().len(), 7);
        assert_eq!(a.player().state, PlayState::Loading);
        assert_eq!(sent(&mut a), vec![play("c3"), prefetch(&["c4", "c5"])]);
    }

    #[test]
    fn unplayable_songs_never_play_and_are_skipped_in_the_queue() {
        let songs: Vec<Song> = (0..6).map(|i| song(i, i != 1 && i != 3)).collect();
        let mut a = app_with(songs);
        play_songs_from(&mut a, 1);
        assert!(sent(&mut a).is_empty(), "Enter on an unplayable song sends nothing");
        assert!(a.queue().is_empty());
        assert_eq!(a.player().state, PlayState::Stopped);
        assert!(a.status().unwrap().contains("not available"));
        ch(&mut a, 'a');
        ch(&mut a, 'A');
        assert!(a.queue().is_empty(), "nor can it be queued");
        ch(&mut a, 'k');
        key(&mut a, KeyCode::Enter);
        let ids: Vec<_> = a.queue().entries().iter().map(|e| e.song.catalog_id.clone().unwrap()).collect();
        assert_eq!(ids, ["c0", "c2", "c4", "c5"]);
    }

    #[test]
    fn next_previous_and_restart_after_three_seconds() {
        let mut a = app(5);
        play_songs_from(&mut a, 0);
        playing(&mut a, "c0", 0.0);
        sent(&mut a);
        ch(&mut a, 'n');
        assert_eq!(cur(&a), "c1");
        assert_eq!(sent(&mut a), vec![play("c1"), prefetch(&["c2", "c3"])]);
        playing(&mut a, "c1", 1.0);
        ch(&mut a, 'p');
        assert_eq!(cur(&a), "c0", "early in a song, previous goes back");
        assert_eq!(sent(&mut a), vec![play("c0"), prefetch(&["c1", "c2"])]);
        playing(&mut a, "c0", 0.0);
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 42.0, duration: 200.0 });
        ch(&mut a, 'p');
        assert_eq!(cur(&a), "c0", "past 3 s, previous restarts the song");
        assert_eq!(sent(&mut a), vec![Command::Seek { position: 0.0 }]);
        assert_eq!(a.player().shown, 0.0);
    }

    #[test]
    fn ended_auto_advances_and_stops_at_the_end() {
        let mut a = app(3);
        play_songs_from(&mut a, 1);
        playing(&mut a, "c1", 0.0);
        sent(&mut a);
        a.on_engine_event(Event::Ended { catalog_id: "c0".into() });
        assert_eq!(cur(&a), "c1", "a stale Ended is ignored");
        assert!(sent(&mut a).is_empty());
        a.on_engine_event(Event::Ended { catalog_id: "c1".into() });
        assert_eq!(cur(&a), "c2");
        assert_eq!(sent(&mut a), vec![play("c2"), prefetch(&[])]);
        playing(&mut a, "c2", 0.0);
        a.on_engine_event(Event::Ended { catalog_id: "c2".into() });
        assert_eq!(a.player().state, PlayState::Stopped);
        assert!(sent(&mut a).is_empty());
        assert!(!a.wants_tick(), "no timers once stopped");
    }

    #[test]
    fn repeat_cycles_and_changes_what_ended_does() {
        let mut a = app(2);
        play_songs_from(&mut a, 0);
        sent(&mut a);
        ch(&mut a, 'r');
        assert_eq!(a.repeat(), Repeat::All);
        assert!(sent(&mut a).is_empty(), "the next songs did not change (c0 is playing, never prefetched)");
        a.on_engine_event(Event::Ended { catalog_id: "c0".into() });
        a.on_engine_event(Event::Ended { catalog_id: "c1".into() });
        assert_eq!(cur(&a), "c0", "repeat all wraps");
        ch(&mut a, 'r');
        assert_eq!(a.repeat(), Repeat::One);
        sent(&mut a);
        a.on_engine_event(Event::Ended { catalog_id: "c0".into() });
        assert_eq!(cur(&a), "c0");
        assert_eq!(sent(&mut a), vec![play("c0")], "repeat one replays");
        ch(&mut a, 'n');
        assert_eq!(cur(&a), "c1", "but n still skips");
        ch(&mut a, 'r');
        assert_eq!(a.repeat(), Repeat::Off);
    }

    #[test]
    fn shuffle_keeps_the_playing_song_first_and_prefetches_the_new_next() {
        let mut a = app(40);
        play_songs_from(&mut a, 5);
        sent(&mut a);
        ch(&mut a, 's');
        assert!(a.queue().shuffle());
        assert_eq!(a.queue().pos(), Some(0));
        assert_eq!(cur(&a), "c5");
        let next2 = a.queue().upcoming_ids(2);
        assert_ne!(next2, ["c6", "c7"]);
        assert_eq!(sent(&mut a), vec![Command::Prefetch { catalog_ids: next2 }]);
        ch(&mut a, 's');
        assert!(!a.queue().shuffle());
        assert_eq!(cur(&a), "c5");
        assert_eq!(sent(&mut a), vec![prefetch(&["c6", "c7"])]);
    }

    #[test]
    fn add_and_play_next_change_the_queue_and_prefetch() {
        let mut a = app(10);
        play_songs_from(&mut a, 8);
        sent(&mut a);
        ch(&mut a, 'g');
        ch(&mut a, 'a');
        assert!(a.status().unwrap().contains("Added"));
        assert_eq!(a.queue().len(), 3);
        assert_eq!(sent(&mut a), vec![prefetch(&["c9", "c0"])]);
        ch(&mut a, 'j');
        ch(&mut a, 'A');
        assert_eq!(a.queue().get(1).unwrap().catalog_id.as_deref(), Some("c1"));
        assert_eq!(sent(&mut a), vec![prefetch(&["c1", "c9"])]);
        // Adding at the end changes nothing the engine needs to know.
        ch(&mut a, 'a');
        assert!(sent(&mut a).is_empty());
        assert_eq!(a.queue().len(), 5);
    }

    #[test]
    fn pause_resume_and_resume_after_the_engine_idled_out() {
        let mut a = app(3);
        unfocus(&mut a);
        ch(&mut a, ' ');
        assert!(a.status().unwrap().contains("empty"));
        play_songs_from(&mut a, 0);
        playing(&mut a, "c0", 10.0);
        sent(&mut a);
        assert!(a.wants_tick());
        ch(&mut a, ' ');
        assert_eq!(a.player().state, PlayState::Paused);
        assert!(!a.wants_tick(), "no timer while paused");
        a.on_engine_event(Event::Paused { catalog_id: "c0".into(), position: 12.5 });
        ch(&mut a, ' ');
        assert_eq!(a.player().state, PlayState::Playing);
        assert_eq!(sent(&mut a), vec![Command::Pause, Command::Resume]);
        ch(&mut a, ' ');
        a.on_engine_event(Event::Paused { catalog_id: "c0".into(), position: 12.5 });
        a.on_engine_event(Event::Exiting { reason: "idle".into() });
        assert_eq!(a.player().state, PlayState::Paused);
        assert!(!a.engine_alive());
        sent(&mut a);
        ch(&mut a, ' ');
        assert_eq!(
            sent(&mut a),
            vec![Command::Play { catalog_id: "c0".into(), position: Some(12.5) }, prefetch(&["c1", "c2"])],
            "resuming a stopped engine replays from the paused position and re-sends the prefetch"
        );
    }

    #[test]
    fn an_engine_that_dies_mid_song_is_restarted_once() {
        let mut a = app(3);
        play_songs_from(&mut a, 0);
        playing(&mut a, "c0", 0.0);
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 30.0, duration: 200.0 });
        sent(&mut a);
        a.on_engine_event(Event::Exiting { reason: "crash".into() });
        assert_eq!(
            sent(&mut a),
            vec![Command::Play { catalog_id: "c0".into(), position: Some(30.0) }, prefetch(&["c1", "c2"])]
        );
        a.on_engine_event(Event::Exiting { reason: "crash".into() });
        assert!(sent(&mut a).is_empty(), "only one automatic restart");
        assert_eq!(a.player().state, PlayState::Paused);
        assert!(a.status().unwrap().contains("press space"));
    }

    #[test]
    fn pause_while_loading_stops_the_load_and_space_plays_from_there() {
        let mut a = app(3);
        play_songs_from(&mut a, 0);
        sent(&mut a);
        assert_eq!(a.player().state, PlayState::Loading);
        ch(&mut a, ' ');
        assert_eq!(sent(&mut a), vec![Command::Stop], "the engine ignores Pause before the song starts");
        assert_eq!(a.player().state, PlayState::Paused);
        assert!(!a.wants_tick());
        // Reports the engine sent before it took the Stop are stale: no audio, no flip to Playing.
        a.on_engine_event(Event::Loading { catalog_id: "c0".into() });
        playing(&mut a, "c0", 0.2);
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 0.4, duration: 200.0 });
        assert_eq!(a.player().state, PlayState::Paused);
        assert_eq!(a.player().shown, 0.0);
        ch(&mut a, ' ');
        assert_eq!(sent(&mut a), vec![play("c0")], "resuming plays it again (the next songs did not change)");
        assert_eq!(a.player().state, PlayState::Loading);
        playing(&mut a, "c0", 0.0);
        assert_eq!(a.player().state, PlayState::Playing);

        // A resume from later in the song, paused before it starts, resumes from there again.
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 12.5, duration: 200.0 });
        a.on_engine_event(Event::Exiting { reason: "crash".into() });
        assert_eq!(sent(&mut a)[0], Command::Play { catalog_id: "c0".into(), position: Some(12.5) });
        ch(&mut a, ' ');
        ch(&mut a, ' ');
        assert_eq!(
            sent(&mut a),
            vec![Command::Stop, Command::Play { catalog_id: "c0".into(), position: Some(12.5) }]
        );
    }

    #[test]
    fn previous_while_loading_later_in_a_song_asks_for_it_from_the_start() {
        let mut a = app(3);
        play_songs_from(&mut a, 1);
        playing(&mut a, "c1", 0.0);
        a.on_engine_event(Event::Position { catalog_id: "c1".into(), position: 30.0, duration: 200.0 });
        ch(&mut a, ' ');
        a.on_engine_event(Event::Exiting { reason: "idle".into() });
        ch(&mut a, ' ');
        assert_eq!(a.player().state, PlayState::Loading);
        assert_eq!(a.player().shown, 30.0);
        sent(&mut a);
        ch(&mut a, 'p');
        assert_eq!(cur(&a), "c1", "past 3 s, previous restarts the song");
        assert_eq!(sent(&mut a), vec![play("c1")], "a Play from the start, not a Seek the engine would ignore");
        assert_eq!(a.player().shown, 0.0);
    }

    #[test]
    fn a_song_the_engine_drops_after_an_error_stops_and_never_restarts_by_itself() {
        let mut a = app(3);
        play_songs_from(&mut a, 0);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        a.on_engine_event_at(Event::Playing { catalog_id: "c0".into(), position: 0.0, duration: 200.0, first_audio_ms: None }, t0);
        a.on_engine_event_at(Event::Position { catalog_id: "c0".into(), position: 42.0, duration: 200.0 }, t0);
        sent(&mut a);

        // A harmless error (a failed seek): positions keep coming, so it keeps playing.
        a.on_engine_event_at(Event::Error { catalog_id: Some("c0".into()), message: "seek: busy".into(), fatal: false }, t0);
        a.on_engine_event_at(Event::Position { catalog_id: "c0".into(), position: 42.25, duration: 200.0 }, at(250));
        a.on_tick(at(2000));
        assert_eq!(a.player().state, PlayState::Playing);
        a.on_engine_event_at(Event::Position { catalog_id: "c0".into(), position: 44.0, duration: 200.0 }, at(2000));

        // A media error drops the song: no Ended, no more positions.
        a.on_engine_event_at(Event::Error { catalog_id: Some("c0".into()), message: "media engine error code 3".into(), fatal: false }, at(2000));
        a.on_tick(at(2500));
        assert_eq!(a.player().state, PlayState::Playing, "not yet known whether it survived");
        a.on_tick(at(2000) + ERROR_GRACE);
        assert_eq!(a.player().state, PlayState::Paused);
        assert_eq!(a.player().hold, Hold::Lost);
        assert_eq!(a.player().shown, 44.0, "where the engine last reported it, not where the bar drifted to");
        assert!(!a.wants_tick(), "no 4 Hz timer for a song that is not playing");
        let status = a.status().unwrap();
        assert!(status.contains("media engine error") && status.contains("space"), "{status}");
        assert!(sent(&mut a).is_empty(), "no advance and no retry");

        // The engine idles out a minute later: the song does not start again by itself.
        a.on_engine_event_at(Event::Exiting { reason: "idle for 60 s".into() }, at(62_000));
        assert!(sent(&mut a).is_empty());
        assert_eq!(a.player().state, PlayState::Paused);
        // Space plays it again from where it stopped.
        ch(&mut a, ' ');
        assert_eq!(
            sent(&mut a),
            vec![Command::Play { catalog_id: "c0".into(), position: Some(44.0) }, prefetch(&["c1", "c2"])]
        );
    }

    #[test]
    fn a_song_taken_for_lost_that_reports_again_is_playing_after_all() {
        let mut a = app(3);
        play_songs_from(&mut a, 0);
        let t0 = Instant::now();
        a.on_engine_event_at(Event::Position { catalog_id: "c0".into(), position: 5.0, duration: 200.0 }, t0);
        a.on_engine_event_at(Event::Playing { catalog_id: "c0".into(), position: 5.0, duration: 200.0, first_audio_ms: None }, t0);
        a.on_engine_event_at(Event::Error { catalog_id: None, message: "slow".into(), fatal: false }, t0);
        a.on_tick(t0 + ERROR_GRACE);
        assert_eq!(a.player().hold, Hold::Lost);
        a.on_engine_event_at(Event::Position { catalog_id: "c0".into(), position: 6.5, duration: 200.0 }, t0 + ERROR_GRACE);
        assert_eq!(a.player().state, PlayState::Playing);
        assert_eq!(a.player().hold, Hold::Held);
        assert_eq!(a.status(), None);
    }

    #[test]
    fn a_resume_the_engine_cannot_honour_is_noticed_and_space_plays_again() {
        let mut a = app(3);
        play_songs_from(&mut a, 0);
        playing(&mut a, "c0", 0.0);
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 20.0, duration: 200.0 });
        ch(&mut a, ' ');
        a.on_engine_event(Event::Paused { catalog_id: "c0".into(), position: 20.0 });
        sent(&mut a);
        ch(&mut a, ' ');
        assert_eq!(sent(&mut a), vec![Command::Resume]);
        assert_eq!(a.player().state, PlayState::Playing);
        // The engine no longer holds the song: Resume goes unanswered.
        a.on_tick(Instant::now() + RESUME_GRACE + Duration::from_millis(10));
        assert_eq!(a.player().state, PlayState::Paused);
        assert!(!a.wants_tick());
        ch(&mut a, ' ');
        assert_eq!(sent(&mut a), vec![Command::Play { catalog_id: "c0".into(), position: Some(20.0) }]);

        // A resume the engine honours clears the check.
        let mut b = app(3);
        play_songs_from(&mut b, 0);
        playing(&mut b, "c0", 3.0);
        ch(&mut b, ' ');
        ch(&mut b, ' ');
        playing(&mut b, "c0", 3.0);
        b.on_tick(Instant::now() + RESUME_GRACE + Duration::from_millis(10));
        assert_eq!(b.player().state, PlayState::Playing);
    }

    #[test]
    fn an_engine_exiting_long_after_its_last_report_is_not_restarted() {
        let mut a = app(3);
        play_songs_from(&mut a, 0);
        let t0 = Instant::now();
        a.on_engine_event_at(Event::Playing { catalog_id: "c0".into(), position: 10.0, duration: 200.0, first_audio_ms: None }, t0);
        sent(&mut a);
        a.on_engine_event_at(Event::Exiting { reason: "idle for 60 s".into() }, t0 + RETRY_WINDOW + Duration::from_secs(58));
        assert!(sent(&mut a).is_empty(), "the song had long gone quiet: no surprise restart");
        assert_eq!(a.player().state, PlayState::Paused);
        assert!(a.status().unwrap().contains("press space"));
    }

    #[test]
    fn a_fresh_engine_process_gets_the_prefetch_again() {
        let mut a = app(5);
        play_songs_from(&mut a, 0);
        assert_eq!(sent(&mut a), vec![play("c0"), prefetch(&["c1", "c2"])]);
        key(&mut a, KeyCode::Enter);
        assert_eq!(sent(&mut a), vec![play("c0")], "same process, same next songs: no prefetch");
        // The old process exited and the Play started a new one before its Exiting arrived (the
        // link drops events from a replaced process).
        a.engine_mut().generation += 1;
        key(&mut a, KeyCode::Enter);
        assert_eq!(sent(&mut a), vec![play("c0"), prefetch(&["c1", "c2"])], "the new process gets it too");
    }

    #[test]
    fn enter_on_a_50k_playlist_shares_its_songs_with_the_queue() {
        let songs: Vec<Song> = (0..50_000).map(|i| song(i, i % 23 != 22)).collect();
        let catalog = FakeCatalog::new(songs).with_playlist(Playlist { name: "All".into(), ..Playlist::default() }, (0..50_000).collect());
        let mut a = App::new(catalog, RecordingEngine::default(), Saved { volume: 0.5, view: View::Playlists }).with_seed(3);
        a.set_rows(50);
        key(&mut a, KeyCode::Enter);
        let open = a.playlists.open.as_ref().unwrap();
        assert_eq!(open.songs.len(), 50_000);
        let first = open.songs[0].clone();
        let t = Instant::now();
        key(&mut a, KeyCode::Enter);
        let took = t.elapsed();
        assert_eq!(a.queue().len(), 50_000 - 50_000 / 23);
        assert!(!a.has_deferred(), "nothing left for later");
        assert!(Arc::ptr_eq(&a.queue().entries()[0].song, &first), "the queue holds the playlist's songs, not copies");
        assert!(took < Duration::from_millis(16), "Enter on a 50,000-song playlist took {took:?}");
    }

    #[test]
    fn seek_and_volume_clamp() {
        let mut a = app(2);
        unfocus(&mut a);
        key(&mut a, KeyCode::Left);
        assert!(sent(&mut a).is_empty(), "nothing to seek when stopped");
        play_songs_from(&mut a, 0);
        playing(&mut a, "c0", 2.0);
        sent(&mut a);
        key(&mut a, KeyCode::Left);
        assert_eq!(sent(&mut a), vec![Command::Seek { position: 0.0 }]);
        key(&mut a, KeyCode::Right);
        key(&mut a, KeyCode::Right);
        assert_eq!(sent(&mut a), vec![Command::Seek { position: 5.0 }, Command::Seek { position: 10.0 }]);
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 198.0, duration: 200.0 });
        key(&mut a, KeyCode::Right);
        assert_eq!(sent(&mut a), vec![Command::Seek { position: 200.0 }]);

        for _ in 0..30 {
            ch(&mut a, '+');
        }
        assert_eq!(a.volume_percent(), 100);
        let ups = sent(&mut a);
        assert_eq!(ups.len(), 10, "no commands once at the top");
        assert_eq!(ups.last(), Some(&Command::SetVolume { volume: 1.0 }));
        for _ in 0..40 {
            ch(&mut a, '-');
        }
        assert_eq!(a.volume_percent(), 0);
        assert_eq!(sent(&mut a).last(), Some(&Command::SetVolume { volume: 0.0 }));
        ch(&mut a, '=');
        assert_eq!(a.volume_percent(), 5);
        assert_eq!(a.saved().volume, 0.05);
    }

    #[test]
    fn engine_events_drive_the_now_playing_state() {
        let mut a = app(3);
        play_songs_from(&mut a, 0);
        a.on_engine_event(Event::Loading { catalog_id: "c0".into() });
        assert_eq!(a.player().state, PlayState::Loading);
        a.on_engine_event(Event::NoOutputDevice);
        assert!(a.player().no_output);
        a.on_engine_event(Event::Playing { catalog_id: "c0".into(), position: 0.0, duration: 180.0, first_audio_ms: None });
        assert!(!a.player().no_output);
        assert_eq!(a.player().duration, 180.0);
        // Position reports for another song are stale and ignored.
        a.on_engine_event(Event::Position { catalog_id: "c9".into(), position: 99.0, duration: 300.0 });
        assert_eq!(a.player().shown, 0.0);
        // A failed prefetch of another song does not disturb playback.
        a.on_engine_event(Event::Error { catalog_id: Some("c2".into()), message: "nope".into(), fatal: false });
        assert_eq!(a.status(), None);
        a.on_engine_event(Event::Error { catalog_id: Some("c0".into()), message: "license denied".into(), fatal: false });
        assert!(a.status().unwrap().contains("license denied"));
    }

    #[test]
    fn the_tick_moves_the_bar_but_never_far_past_the_last_report() {
        let mut a = app(2);
        play_songs_from(&mut a, 0);
        playing(&mut a, "c0", 10.0);
        let at = a.player.at.unwrap();
        a.take_dirty();
        a.on_tick(at + Duration::from_millis(250));
        assert!((a.player().shown - 10.25).abs() < 1e-9);
        assert!(a.take_dirty());
        a.on_tick(at + Duration::from_secs(30));
        assert!((a.player().shown - 11.0).abs() < 1e-9, "a stalled engine freezes the bar after a second");
    }

    #[test]
    fn views_switch_load_and_drill_down() {
        let mut a = app(12);
        unfocus(&mut a);
        ch(&mut a, '3');
        assert_eq!(a.view(), View::Albums);
        assert_eq!(a.albums.items.len(), 3);
        key(&mut a, KeyCode::Enter);
        let open = a.albums.open.as_ref().unwrap();
        assert_eq!(open.songs.len(), 4);
        key(&mut a, KeyCode::Enter);
        assert_eq!(cur(&a), "c0");
        assert_eq!(a.queue().len(), 4, "the album from that song on");
        key(&mut a, KeyCode::Esc);
        assert!(a.albums.open.is_none());
        ch(&mut a, 'j');
        sent(&mut a);
        ch(&mut a, 'a');
        assert_eq!(a.queue().len(), 8, "a on an album queues all of it");
        ch(&mut a, '5');
        assert_eq!(a.view(), View::Queue);
        assert_eq!(a.queue_cursor.selected, 0);
        ch(&mut a, 'G');
        ch(&mut a, 'x');
        assert_eq!(a.queue().len(), 7);
        ch(&mut a, 'g');
        ch(&mut a, 'x');
        assert_eq!(a.queue().len(), 7, "the playing song stays");
        ch(&mut a, 'j');
        key(&mut a, KeyCode::Enter);
        assert_eq!(cur(&a), "c1");
        ch(&mut a, 'l');
        assert!(a.lyrics_shown());
        assert_eq!(a.lyrics_wanted(), Some("c1"));
        a.set_lyrics("c1".into(), vec![]);
        assert_eq!(a.lyrics_wanted(), None);
        ch(&mut a, 'q');
        assert!(a.should_quit());
        assert_eq!(sent(&mut a).last(), Some(&Command::Shutdown));
    }

    #[test]
    fn paging_keeps_only_a_window_of_the_songs_list() {
        let mut a = app(5000);
        unfocus(&mut a);
        ch(&mut a, '2');
        assert!(a.songs.window.len() < 600);
        for _ in 0..100 {
            key(&mut a, KeyCode::PageDown);
        }
        assert_eq!(a.songs.cursor.selected, 1000);
        assert!(a.songs.row(1000).is_some());
        ch(&mut a, 'G');
        assert_eq!(a.songs.cursor.selected, 4999);
        assert_eq!(a.songs.row(4999), a.catalog().all_songs().last());
        assert!(a.songs.window.len() < 600);
    }

    #[test]
    fn enter_on_a_long_list_queues_the_rest_after_the_frame_and_before_the_next_key() {
        let mut a = app(5000);
        play_songs_from(&mut a, 2);
        assert!(a.has_deferred());
        assert!(a.queue().len() < 600, "only the rows in memory so far");
        assert_eq!(sent(&mut a), vec![play("c2"), prefetch(&["c3", "c4"])]);
        ch(&mut a, '5');
        assert!(!a.has_deferred(), "the next key finished it first");
        assert_eq!(a.queue().len(), 4998);
        assert_eq!(a.queue().entries().last().unwrap().song.name, a.catalog().all_songs().last().unwrap().name);
        assert!(sent(&mut a).is_empty(), "the next two did not change");

        // With shuffle on, the rest is shuffled in behind the playing song.
        let mut b = app(5000);
        unfocus(&mut b);
        ch(&mut b, 's');
        play_songs_from(&mut b, 0);
        b.run_deferred();
        assert_eq!(b.queue().len(), 5000);
        assert_eq!(b.queue().pos(), Some(0));
        let tail_in_order = b.queue().entries()[1..].windows(2).all(|w| w[0].seq < w[1].seq);
        assert!(!tail_in_order, "the whole rest is shuffled");
    }

    #[test]
    fn key_releases_are_ignored_and_altgr_characters_count_as_plain() {
        let mut a = app(2);
        a.handle_key(KeyEvent::new_with_kind(KeyCode::Char('x'), KeyModifiers::NONE, KeyEventKind::Release));
        assert_eq!(a.search_query(), "");
        unfocus(&mut a);
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        a.handle_key(KeyEvent::new(KeyCode::Char('+'), altgr));
        assert_eq!(a.volume_percent(), 55);
        a.handle_key(KeyEvent::new(KeyCode::Char('+'), KeyModifiers::CONTROL));
        assert_eq!(a.volume_percent(), 55, "Ctrl+key is not a binding");
        a.handle_key(KeyEvent::new(KeyCode::Char('/'), altgr));
        assert!(a.search_focused());
        a.handle_key(KeyEvent::new(KeyCode::Char('@'), altgr));
        assert_eq!(a.search_query(), "@");
    }

    fn warm(id: &str) -> Command {
        Command::Warm { catalog_id: id.into() }
    }

    #[test]
    fn auto_warm_is_off_unless_enabled() {
        let mut a = app(5);
        ch(&mut a, 'x');
        key(&mut a, KeyCode::Down);
        assert!(sent(&mut a).iter().all(|c| !matches!(c, Command::Warm { .. })));
    }

    #[test]
    fn auto_warm_warms_at_once_with_the_first_playable_song() {
        let songs = vec![song(0, false), song(1, true), song(2, true)];
        let mut a = app_with(songs);
        a.enable_auto_warm();
        // Song 000 is not playable: the warm-up uses the first playable one.
        assert_eq!(sent(&mut a), vec![warm("c1")]);
        // Keys while the engine comes up do not warm it again.
        ch(&mut a, 's');
        key(&mut a, KeyCode::Down);
        assert!(sent(&mut a).iter().all(|c| !matches!(c, Command::Warm { .. })));
    }

    #[test]
    fn a_warmed_engine_is_alive_and_a_departed_one_is_warmed_again_on_the_next_key() {
        let mut a = app(3);
        a.enable_auto_warm();
        assert_eq!(sent(&mut a), vec![warm("c0")]);
        a.on_engine_event(Event::Ready { startup_ms: 1 });
        a.on_engine_event(Event::Warmed { catalog_id: "c0".into(), ms: 3000 });
        assert!(a.engine_alive());
        ch(&mut a, 'x');
        assert!(sent(&mut a).iter().all(|c| !matches!(c, Command::Warm { .. })), "alive and warm: nothing to do");
        // The engine leaves after its idle time; long after the last warm, a key warms anew.
        a.on_engine_event(Event::Exiting { reason: "idle for 600 s".into() });
        a.last_warm = Some(Instant::now() - WARM_RETRY - Duration::from_secs(1));
        ch(&mut a, 'y');
        assert!(sent(&mut a).contains(&warm("c0")));
    }

    #[test]
    fn warming_prefers_the_current_song() {
        let mut a = app(5);
        key(&mut a, KeyCode::Char('2')); // the songs view
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Enter); // plays song 001
        let current = cur(&a);
        a.on_engine_event(Event::Playing { catalog_id: current.clone(), position: 0.0, duration: 200.0, first_audio_ms: Some(12) });
        key(&mut a, KeyCode::Char(' ')); // pause
        a.on_engine_event(Event::Paused { catalog_id: current.clone(), position: 1.0 });
        // A paused song's engine idles out (the app does not restart it for a paused song).
        a.on_engine_event(Event::Exiting { reason: "idle for 600 s".into() });
        assert!(!a.engine_alive());
        sent(&mut a);
        a.enable_auto_warm();
        assert_eq!(sent(&mut a), vec![warm(&current)]);
    }

    #[test]
    fn enter_on_a_stopped_engine_sends_only_the_play_never_a_warm_up_first() {
        let mut a = app(5);
        a.enable_auto_warm();
        sent(&mut a); // the launch warm-up
        a.on_engine_event(Event::Exiting { reason: "idle for 600 s".into() });
        a.last_warm = None;
        key(&mut a, KeyCode::Char('2'));
        sent(&mut a); // switching views on a stopped engine warms it: fine, not a play
        a.on_engine_event(Event::Exiting { reason: "idle for 600 s".into() });
        a.last_warm = None;
        key(&mut a, KeyCode::Enter);
        let cmds = sent(&mut a);
        assert!(cmds.iter().any(|c| matches!(c, Command::Play { .. })), "{cmds:?}");
        assert!(cmds.iter().all(|c| !matches!(c, Command::Warm { .. })), "the user's choice is never preceded by a warm-up: {cmds:?}");
    }

    #[test]
    fn the_song_under_the_cursor_is_prefetched_first_when_idle_and_after_the_queue_when_playing() {
        let mut a = app(6);
        a.on_engine_event(Event::Ready { startup_ms: 1 });
        a.enable_highlight_prefetch();
        key(&mut a, KeyCode::Esc); // leave the search box (focused at start)
        key(&mut a, KeyCode::Char('2')); // songs view, cursor on song 000
        assert_eq!(a.view(), View::Songs);
        sent(&mut a);
        key(&mut a, KeyCode::Down);
        assert_eq!(sent(&mut a), vec![Command::Prefetch { catalog_ids: vec!["c1".into()] }]);
        key(&mut a, KeyCode::Enter); // plays song 001; queue next: 002, 003
        a.on_engine_event(Event::Playing { catalog_id: "c1".into(), position: 0.0, duration: 200.0, first_audio_ms: Some(10) });
        sent(&mut a);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down);
        key(&mut a, KeyCode::Down); // cursor on song 004
        let last = sent(&mut a).into_iter().filter(|c| matches!(c, Command::Prefetch { .. })).last();
        assert_eq!(last, Some(Command::Prefetch { catalog_ids: vec!["c2".into(), "c3".into(), "c4".into()] }));
    }

    #[test]
    fn an_unplayable_song_under_the_cursor_is_not_prefetched() {
        let mut a = app_with(vec![song(0, true), song(1, false), song(2, true)]);
        a.on_engine_event(Event::Ready { startup_ms: 1 });
        a.enable_highlight_prefetch();
        key(&mut a, KeyCode::Esc);
        key(&mut a, KeyCode::Char('2'));
        assert_eq!(a.view(), View::Songs);
        sent(&mut a);
        key(&mut a, KeyCode::Down); // song 001: not playable
        assert!(sent(&mut a).iter().all(|c| match c {
            Command::Prefetch { catalog_ids } => !catalog_ids.iter().any(|id| id == "c1"),
            _ => true,
        }));
    }

    // ---- remote control (handle_control) ----

    mod remote_control {
        use super::*;
        use prestissimo_protocol::control::{ControlRequest as Req, ControlResponse as Resp, SongInfo};

        fn info(i: usize, playable: bool) -> SongInfo {
            SongInfo {
                catalog_id: playable.then(|| format!("c{i}")),
                name: format!("Song {i:03}"),
                artist: format!("Artist {}", i % 3),
                album: format!("Album {}", i / 4),
                duration_ms: 200_000,
            }
        }

        fn infos(range: std::ops::Range<usize>) -> Vec<SongInfo> {
            range.map(|i| info(i, true)).collect()
        }

        fn err(message: &str) -> Resp {
            Resp::Error { message: message.into() }
        }

        fn queue_ids(a: &TestApp) -> Vec<String> {
            a.queue().entries().iter().map(|e| e.song.catalog_id.clone().unwrap()).collect()
        }

        #[test]
        fn play_replaces_the_queue_with_the_list_and_starts_songs_start_like_enter() {
            let mut a = app(5);
            a.set_status("an old message");
            let list: Vec<SongInfo> = (10..16).map(|i| info(i, i != 12)).collect();
            assert_eq!(a.handle_control(Req::Play { songs: list.clone(), start: 1 }), Resp::Ok);
            assert_eq!(cur(&a), "c11");
            assert_eq!(queue_ids(&a), ["c10", "c11", "c13", "c14", "c15"], "the whole list, unplayable songs left out");
            assert_eq!(a.queue().pos(), Some(1), "songs[start] is current");
            assert_eq!(sent(&mut a), vec![play("c11"), prefetch(&["c13", "c14"])]);
            assert_eq!(a.player().state, PlayState::Loading);
            assert_eq!(a.player().duration, 200.0);
            assert_eq!(a.status(), None, "a command clears the status line, as a key does");
            let np = a.now_playing().unwrap();
            assert_eq!((np.song.name.as_str(), np.song.artist.as_str(), np.state.as_str()), ("Song 011", "Artist 2", "loading"));

            // Starting on an unplayable song plays the next playable one.
            assert_eq!(a.handle_control(Req::Play { songs: list.clone(), start: 2 }), Resp::Ok);
            assert_eq!(cur(&a), "c13");
            assert_eq!(queue_ids(&a), ["c10", "c11", "c13", "c14", "c15"]);
            assert_eq!(a.queue().pos(), Some(2));
            sent(&mut a);

            assert_eq!(a.handle_control(Req::Play { songs: Vec::new(), start: 0 }), err("no playable songs"));
            assert_eq!(a.handle_control(Req::Play { songs: list.clone(), start: 6 }), err("start 6 is past the end of the list (6 songs)"));
            let none = vec![info(1, false), SongInfo { catalog_id: Some(" ".into()), ..info(2, true) }];
            assert_eq!(a.handle_control(Req::Play { songs: none, start: 0 }), err("no playable songs"));
            let only_before = vec![info(1, true), info(2, false)];
            assert_eq!(a.handle_control(Req::Play { songs: only_before, start: 1 }), err("no playable song from start 1 on"));
            assert!(sent(&mut a).is_empty(), "a refused Play sends nothing");
            assert_eq!(cur(&a), "c13", "and leaves the queue alone");
        }

        #[test]
        fn previous_after_play_with_a_later_start_goes_back_into_the_list() {
            let mut a = app(3);
            assert_eq!(a.handle_control(Req::Play { songs: infos(20..25), start: 3 }), Resp::Ok);
            assert_eq!(cur(&a), "c23");
            assert_eq!(sent(&mut a), vec![play("c23"), prefetch(&["c24"])]);
            match a.handle_control(Req::Queue { limit: 10 }) {
                Resp::Queue { current: Some(0), songs } => assert_eq!(songs.len(), 2, "from the current song on: c23, c24"),
                other => panic!("{other:?}"),
            }
            assert_eq!(a.handle_control(Req::Previous), Resp::Ok);
            assert_eq!(cur(&a), "c22");
            assert_eq!(sent(&mut a)[0], play("c22"));
            assert_eq!(a.handle_control(Req::Previous), Resp::Ok);
            assert_eq!(a.handle_control(Req::Previous), Resp::Ok);
            assert_eq!(cur(&a), "c20", "back to the first song given");
        }

        #[test]
        fn play_with_shuffle_on_plays_songs_start_and_keeps_the_list_order_for_shuffle_off() {
            let mut a = app(3);
            unfocus(&mut a);
            ch(&mut a, 's');
            assert!(a.queue().shuffle());
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Play { songs: infos(30..40), start: 4 }), Resp::Ok);
            assert_eq!(cur(&a), "c34");
            assert_eq!(a.queue().pos(), Some(0), "the playing song leads, as the shuffle key makes it");
            let mut ids = queue_ids(&a);
            assert_ne!(ids[1..], ["c30", "c31", "c32", "c33", "c35", "c36", "c37", "c38", "c39"], "the rest is shuffled");
            ids.sort();
            assert_eq!(ids, (30..40).map(|i| format!("c{i}")).collect::<Vec<_>>(), "every song given is queued");
            assert_eq!(sent(&mut a)[0], play("c34"));
            ch(&mut a, 's');
            assert!(!a.queue().shuffle());
            assert_eq!(queue_ids(&a), (30..40).map(|i| format!("c{i}")).collect::<Vec<_>>(), "shuffle off: the list's order");
            assert_eq!(cur(&a), "c34");
            assert_eq!(a.queue().pos(), Some(4));
        }

        #[test]
        fn play_finishes_a_pending_long_list_first_so_none_of_it_leaks_into_the_new_queue() {
            let mut a = app(2_000);
            play_songs_from(&mut a, 0);
            assert!(a.has_deferred(), "the rest of the library is queued after the frame");
            assert_eq!(a.handle_control(Req::Play { songs: infos(5_000..5_003), start: 0 }), Resp::Ok);
            assert!(!a.has_deferred());
            assert_eq!(queue_ids(&a), ["c5000", "c5001", "c5002"]);
        }

        #[test]
        fn enqueue_adds_next_or_at_the_end_and_prefetches() {
            let mut a = app(10);
            play_songs_from(&mut a, 8); // queue: c8, c9
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Enqueue { songs: vec![info(20, true), info(21, false)], next: false }), Resp::Ok);
            assert_eq!(queue_ids(&a), ["c8", "c9", "c20"]);
            assert_eq!(a.status(), Some("Added to the queue: \"Song 020\""));
            assert_eq!(sent(&mut a), vec![prefetch(&["c9", "c20"])]);
            assert_eq!(a.handle_control(Req::Enqueue { songs: infos(30..32), next: true }), Resp::Ok);
            assert_eq!(queue_ids(&a), ["c8", "c30", "c31", "c9", "c20"]);
            assert_eq!(a.status(), Some("Playing next: 2 songs"));
            assert_eq!(sent(&mut a), vec![prefetch(&["c30", "c31"])]);
            assert_eq!(cur(&a), "c8", "the playing song stays");
            assert_eq!(a.handle_control(Req::Enqueue { songs: vec![info(40, false)], next: true }), err("no playable songs"));
            assert_eq!(a.handle_control(Req::Enqueue { songs: Vec::new(), next: false }), err("no playable songs"));
            assert_eq!(a.queue().len(), 5);
        }

        #[test]
        fn songs_queued_on_an_empty_queue_wait_until_resume_plays_the_first() {
            let mut a = app(3);
            assert_eq!(a.handle_control(Req::Enqueue { songs: infos(40..42), next: false }), Resp::Ok);
            assert_eq!(a.player().state, PlayState::Stopped);
            assert!(a.now_playing().is_none());
            assert!(sent(&mut a).is_empty(), "queueing alone plays nothing");
            assert_eq!(a.handle_control(Req::Resume), Resp::Ok);
            assert_eq!(cur(&a), "c40");
            assert_eq!(sent(&mut a)[0], play("c40"));
        }

        #[test]
        fn pause_resume_and_toggle_act_like_space() {
            let mut a = app(3);
            assert_eq!(a.handle_control(Req::Pause), err("nothing playing"));
            assert_eq!(a.handle_control(Req::Resume), err("the queue is empty"));
            assert_eq!(a.handle_control(Req::TogglePause), err("the queue is empty"));
            assert_eq!(a.status(), None, "errors go to the caller, not the status line");
            play_songs_from(&mut a, 0);
            playing(&mut a, "c0", 10.0);
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Resume), Resp::Ok);
            assert!(sent(&mut a).is_empty(), "resuming what plays is a no-op");
            assert_eq!(a.handle_control(Req::Pause), Resp::Ok);
            assert_eq!(a.player().state, PlayState::Paused);
            assert_eq!(a.handle_control(Req::Pause), Resp::Ok);
            assert_eq!(sent(&mut a), vec![Command::Pause], "pausing twice pauses once");
            assert_eq!(a.handle_control(Req::Resume), Resp::Ok);
            assert_eq!(a.player().state, PlayState::Playing);
            assert_eq!(a.handle_control(Req::TogglePause), Resp::Ok);
            assert_eq!(a.handle_control(Req::TogglePause), Resp::Ok);
            assert_eq!(sent(&mut a), vec![Command::Resume, Command::Pause, Command::Resume]);
            // Pausing a song still loading stops the load, as space does.
            assert_eq!(a.handle_control(Req::Next), Resp::Ok);
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Pause), Resp::Ok);
            assert_eq!(sent(&mut a), vec![Command::Stop]);
            assert_eq!(a.player().state, PlayState::Paused);
        }

        #[test]
        fn next_and_previous_move_through_the_queue_and_say_why_they_cannot() {
            let mut a = app(3);
            assert_eq!(a.handle_control(Req::Next), err("the queue is empty"));
            assert_eq!(a.handle_control(Req::Previous), err("nothing playing"));
            play_songs_from(&mut a, 0);
            playing(&mut a, "c0", 0.0);
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Next), Resp::Ok);
            assert_eq!(cur(&a), "c1");
            assert_eq!(sent(&mut a), vec![play("c1"), prefetch(&["c2"])]);
            assert_eq!(a.handle_control(Req::Next), Resp::Ok);
            assert_eq!(a.handle_control(Req::Next), err("end of the queue"));
            assert_eq!(cur(&a), "c2");
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Previous), Resp::Ok);
            assert_eq!(cur(&a), "c1");
            assert_eq!(sent(&mut a)[0], play("c1"));
            // Late in a song, previous restarts it.
            playing(&mut a, "c1", 0.0);
            a.on_engine_event(Event::Position { catalog_id: "c1".into(), position: 42.0, duration: 200.0 });
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Previous), Resp::Ok);
            assert_eq!(cur(&a), "c1");
            assert_eq!(sent(&mut a), vec![Command::Seek { position: 0.0 }]);
        }

        #[test]
        fn seek_is_absolute_and_clamped_and_set_volume_is_checked() {
            let mut a = app(3);
            assert_eq!(a.handle_control(Req::Seek { seconds: 10.0 }), err("nothing playing"));
            play_songs_from(&mut a, 0);
            assert_eq!(a.handle_control(Req::Seek { seconds: 10.0 }), err("the song is still loading"));
            playing(&mut a, "c0", 0.0);
            sent(&mut a);
            assert_eq!(a.handle_control(Req::Seek { seconds: 42.5 }), Resp::Ok);
            assert_eq!(a.player().shown, 42.5);
            assert_eq!(a.handle_control(Req::Seek { seconds: 1e9 }), Resp::Ok);
            assert_eq!(a.handle_control(Req::Seek { seconds: -5.0 }), Resp::Ok);
            for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert_eq!(a.handle_control(Req::Seek { seconds: bad }), err("seconds must be a number"));
            }
            assert_eq!(
                sent(&mut a),
                vec![Command::Seek { position: 42.5 }, Command::Seek { position: 200.0 }, Command::Seek { position: 0.0 }]
            );

            assert_eq!(a.handle_control(Req::SetVolume { percent: 30 }), Resp::Ok);
            assert_eq!(a.handle_control(Req::SetVolume { percent: 30 }), Resp::Ok);
            assert_eq!(a.handle_control(Req::SetVolume { percent: 101 }), err("volume must be 0 to 100 percent"));
            assert_eq!(a.handle_control(Req::SetVolume { percent: 0 }), Resp::Ok);
            assert_eq!(sent(&mut a), vec![Command::SetVolume { volume: 0.3 }, Command::SetVolume { volume: 0.0 }]);
            assert_eq!(a.volume_percent(), 0);
            assert_eq!(a.now_playing().unwrap().volume_percent, 0);
        }

        #[test]
        fn now_playing_and_queue_report_without_touching_anything() {
            let mut a = app(10);
            assert_eq!(a.handle_control(Req::NowPlaying), Resp::NowPlaying { now: None });
            assert_eq!(a.handle_control(Req::Queue { limit: 10 }), Resp::Queue { current: None, songs: Vec::new() });
            play_songs_from(&mut a, 2);
            a.handle_control(Req::Next);
            a.set_status("keep me");
            sent(&mut a);
            match a.handle_control(Req::NowPlaying) {
                Resp::NowPlaying { now: Some(np) } => {
                    assert_eq!(np.song.catalog_id.as_deref(), Some("c3"));
                    assert_eq!(np.state, "loading");
                }
                other => panic!("{other:?}"),
            }
            match a.handle_control(Req::Queue { limit: 3 }) {
                Resp::Queue { current: Some(0), songs } => {
                    let ids: Vec<_> = songs.iter().map(|s| s.catalog_id.clone().unwrap()).collect();
                    assert_eq!(ids, ["c3", "c4", "c5"]);
                    assert_eq!(songs[0].name, "Song 003");
                    assert_eq!(songs[0].duration_ms, 200_000);
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(a.handle_control(Req::Queue { limit: 0 }), Resp::Queue { current: None, songs: Vec::new() });
            match a.handle_control(Req::Queue { limit: 100 }) {
                Resp::Queue { songs, .. } => assert_eq!(songs.len(), 7, "c3 to c9"),
                other => panic!("{other:?}"),
            }
            assert!(sent(&mut a).is_empty());
            assert_eq!(a.status(), Some("keep me"), "queries leave the status line alone");
        }

        #[test]
        fn an_engine_that_cannot_start_makes_the_command_an_error() {
            let mut a = app(3);
            a.engine_mut().fail_with = Some("no engine here".into());
            assert_eq!(a.handle_control(Req::Play { songs: infos(0..2), start: 0 }), err("Engine: no engine here"));
            assert_eq!(a.player().state, PlayState::Stopped);
            a.engine_mut().fail_with = None;
            assert_eq!(a.handle_control(Req::Resume), Resp::Ok);
            assert_eq!(a.player().state, PlayState::Loading);
        }

        #[test]
        fn the_largest_plausible_requests_stay_within_budget() {
            let mut a = app(10);
            // A whole 50,000-song library played from the top, a 10,000-song playlist queued at
            // the end, and a thousand status polls.
            let all = infos(0..50_000);
            let more = infos(50_000..60_000);
            let t = Instant::now();
            assert_eq!(a.handle_control(Req::Play { songs: all, start: 0 }), Resp::Ok);
            let play_took = t.elapsed();
            let t = Instant::now();
            assert_eq!(a.handle_control(Req::Enqueue { songs: more, next: false }), Resp::Ok);
            for _ in 0..1_000 {
                assert!(matches!(a.handle_control(Req::NowPlaying), Resp::NowPlaying { now: Some(_) }));
            }
            match a.handle_control(Req::Queue { limit: 500 }) {
                Resp::Queue { songs, .. } => assert_eq!(songs.len(), 500),
                other => panic!("{other:?}"),
            }
            let rest_took = t.elapsed();
            assert_eq!(a.queue().len(), 60_000);
            eprintln!("Play of 50,000 songs: {play_took:?}; 10,000 queued, 1,000 polls and a 500-song queue: {rest_took:?}");
            assert!(play_took < Duration::from_millis(150), "a 50,000-song Play took {play_took:?}");
            assert!(rest_took < Duration::from_millis(150), "the rest took {rest_took:?}");
        }
    }

    // ---- media keys and the Windows media overlay ----

    use crate::inbox::MediaKey as Mk;

    fn media(app: &mut TestApp, k: Mk) {
        app.handle_media_key(k);
        app.prepare();
    }

    /// `a` got a key and `b` the matching media key, after the same history: both must have sent
    /// the same commands and ended up in the same place. Returns the commands.
    fn same_as_key(a: &mut TestApp, b: &mut TestApp, step: &str) -> Vec<Command> {
        let cmds = sent(a);
        assert_eq!(cmds, sent(b), "{step}: commands");
        assert_eq!(a.player().state, b.player().state, "{step}: state");
        assert_eq!(a.player().shown, b.player().shown, "{step}: position");
        assert_eq!(a.player().hold, b.player().hold, "{step}: hold");
        assert_eq!(cur(a), cur(b), "{step}: current song");
        assert_eq!(a.queue().pos(), b.queue().pos(), "{step}: queue position");
        assert_eq!(a.queue().len(), b.queue().len(), "{step}: queue length");
        assert_eq!(a.status(), b.status(), "{step}: status");
        cmds
    }

    /// The same engine event for both apps.
    fn both(a: &mut TestApp, b: &mut TestApp, ev: Event) {
        let step = format!("{ev:?}");
        a.on_engine_event(ev.clone());
        b.on_engine_event(ev);
        same_as_key(a, b, &step);
    }

    fn space_and_play_pause(a: &mut TestApp, b: &mut TestApp, step: &str) -> Vec<Command> {
        ch(a, ' ');
        media(b, Mk::PlayPause);
        same_as_key(a, b, step)
    }

    #[test]
    fn media_play_pause_toggles_exactly_like_space() {
        let (mut a, mut b) = (app(3), app(3));
        unfocus(&mut a);
        unfocus(&mut b);
        let cmds = space_and_play_pause(&mut a, &mut b, "nothing queued");
        assert!(cmds.is_empty());
        assert!(b.status().unwrap().contains("queue is empty"), "{:?}", b.status());

        play_songs_from(&mut a, 0);
        play_songs_from(&mut b, 0);
        same_as_key(&mut a, &mut b, "enter");
        assert_eq!(b.player().state, PlayState::Loading);
        let cmds = space_and_play_pause(&mut a, &mut b, "while loading");
        assert_eq!(cmds, vec![Command::Stop], "the load is stopped, not paused");
        assert_eq!(b.player().state, PlayState::Paused);
        let cmds = space_and_play_pause(&mut a, &mut b, "paused before it started");
        assert_eq!(cmds, vec![play("c0")]);

        both(&mut a, &mut b, Event::Playing { catalog_id: "c0".into(), position: 0.0, duration: 200.0, first_audio_ms: None });
        both(&mut a, &mut b, Event::Position { catalog_id: "c0".into(), position: 12.5, duration: 200.0 });
        assert_eq!(space_and_play_pause(&mut a, &mut b, "playing"), vec![Command::Pause]);
        assert_eq!(space_and_play_pause(&mut a, &mut b, "paused"), vec![Command::Resume]);
        assert_eq!(b.player().state, PlayState::Playing);

        // Paused, then the engine idles out: it plays again from where it was.
        assert_eq!(space_and_play_pause(&mut a, &mut b, "pause again"), vec![Command::Pause]);
        both(&mut a, &mut b, Event::Paused { catalog_id: "c0".into(), position: 12.5 });
        both(&mut a, &mut b, Event::Exiting { reason: "idle".into() });
        let cmds = space_and_play_pause(&mut a, &mut b, "paused on a stopped engine");
        assert_eq!(cmds, vec![Command::Play { catalog_id: "c0".into(), position: Some(12.5) }, prefetch(&["c1", "c2"])]);

        // Played to the end of the queue: Stopped, with the last song still current.
        for id in ["c0", "c1", "c2"] {
            both(&mut a, &mut b, Event::Playing { catalog_id: id.into(), position: 0.0, duration: 200.0, first_audio_ms: None });
            both(&mut a, &mut b, Event::Ended { catalog_id: id.into() });
        }
        assert_eq!(b.player().state, PlayState::Stopped);
        assert_eq!(cur(&b), "c2");
        let cmds = space_and_play_pause(&mut a, &mut b, "stopped with a current song");
        assert_eq!(cmds.first(), Some(&play("c2")), "it plays the current song: {cmds:?}");
        assert_eq!(b.player().state, PlayState::Loading);
    }

    #[test]
    fn media_play_and_pause_never_do_each_others_job() {
        let mut a = app(3);
        unfocus(&mut a);
        media(&mut a, Mk::Pause);
        assert!(sent(&mut a).is_empty());
        assert_eq!(a.status(), None, "nothing to pause, nothing to say");
        media(&mut a, Mk::Play);
        assert!(sent(&mut a).is_empty());
        assert!(a.status().unwrap().contains("queue is empty"));

        play_songs_from(&mut a, 0);
        sent(&mut a);
        media(&mut a, Mk::Play);
        assert!(sent(&mut a).is_empty(), "already starting");
        assert_eq!(a.player().state, PlayState::Loading);
        media(&mut a, Mk::Pause);
        assert_eq!(sent(&mut a), vec![Command::Stop], "a loading song is stopped, as Space does");
        assert_eq!(a.player().state, PlayState::Paused);
        media(&mut a, Mk::Pause);
        assert!(sent(&mut a).is_empty(), "Pause never resumes");
        media(&mut a, Mk::Play);
        assert_eq!(sent(&mut a), vec![play("c0")]);
        playing(&mut a, "c0", 0.0);
        media(&mut a, Mk::Play);
        assert!(sent(&mut a).is_empty(), "Play never pauses");
        assert_eq!(a.player().state, PlayState::Playing);
        media(&mut a, Mk::Pause);
        assert_eq!(sent(&mut a), vec![Command::Pause]);
        assert_eq!(a.player().state, PlayState::Paused);
        media(&mut a, Mk::Pause);
        assert!(sent(&mut a).is_empty());
        assert_eq!(a.player().state, PlayState::Paused);
        media(&mut a, Mk::Play);
        assert_eq!(sent(&mut a), vec![Command::Resume]);
        assert_eq!(a.player().state, PlayState::Playing);
    }

    #[test]
    fn media_stop_stops_keeps_the_queue_and_ignores_stale_reports() {
        let mut a = app(3);
        media(&mut a, Mk::Stop);
        assert!(sent(&mut a).is_empty(), "nothing to stop");

        play_songs_from(&mut a, 0);
        playing(&mut a, "c0", 0.0);
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 30.0, duration: 200.0 });
        sent(&mut a);
        media(&mut a, Mk::Stop);
        assert_eq!(sent(&mut a), vec![Command::Stop]);
        assert_eq!(a.player().state, PlayState::Stopped);
        assert_eq!(a.player().shown, 0.0);
        assert!(!a.wants_tick(), "no 4 Hz timer once stopped");
        assert_eq!((cur(&a), a.queue().len()), ("c0".to_string(), 3), "the queue stays");
        assert_eq!(a.now_playing().unwrap().state, "stopped");

        // Reports the engine sent before it took the Stop are stale: no advance, no comeback.
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 30.25, duration: 200.0 });
        a.on_engine_event(Event::Ended { catalog_id: "c0".into() });
        playing(&mut a, "c0", 30.5);
        assert!(sent(&mut a).is_empty());
        assert_eq!(cur(&a), "c0");
        assert_eq!(a.player().state, PlayState::Stopped);
        assert_eq!(a.player().shown, 0.0);
        media(&mut a, Mk::Stop);
        assert!(sent(&mut a).is_empty(), "already stopped");

        // Play starts the current song again from the start (the next songs did not change).
        media(&mut a, Mk::PlayPause);
        assert_eq!(sent(&mut a), vec![play("c0")]);
        assert_eq!(a.player().state, PlayState::Loading);
        media(&mut a, Mk::Stop);
        assert_eq!(sent(&mut a), vec![Command::Stop], "a load is stopped too");
        assert_eq!(a.player().state, PlayState::Stopped);
        media(&mut a, Mk::Play);
        assert_eq!(sent(&mut a), vec![play("c0")]);

        // Paused on an engine that idled out: stopping just forgets the position.
        playing(&mut a, "c0", 0.0);
        a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 40.0, duration: 200.0 });
        media(&mut a, Mk::Pause);
        a.on_engine_event(Event::Exiting { reason: "idle".into() });
        sent(&mut a);
        media(&mut a, Mk::Stop);
        assert_eq!(a.player().state, PlayState::Stopped);
        sent(&mut a);
        media(&mut a, Mk::Play);
        assert_eq!(sent(&mut a), vec![play("c0"), prefetch(&["c1", "c2"])], "from the start, on a fresh engine");

        // An engine that cannot take the Stop leaves playback as it was, and says so.
        playing(&mut a, "c0", 1.0);
        a.engine_mut().fail_with = Some("pipe closed".into());
        media(&mut a, Mk::Stop);
        assert_eq!(a.player().state, PlayState::Playing);
        assert!(a.status().unwrap().contains("pipe closed"), "{:?}", a.status());
    }

    #[test]
    fn media_next_and_previous_do_exactly_what_n_and_p_do() {
        let (mut a, mut b) = (app(4), app(4));
        unfocus(&mut a);
        unfocus(&mut b);
        let step = |a: &mut TestApp, b: &mut TestApp, c: char, what: &str| {
            ch(a, c);
            media(b, if c == 'n' { Mk::Next } else { Mk::Previous });
            same_as_key(a, b, what)
        };
        assert!(step(&mut a, &mut b, 'n', "next, nothing queued").is_empty());
        assert!(step(&mut a, &mut b, 'p', "previous, nothing queued").is_empty());

        play_songs_from(&mut a, 0);
        play_songs_from(&mut b, 0);
        same_as_key(&mut a, &mut b, "enter");
        assert_eq!(step(&mut a, &mut b, 'n', "next")[0], play("c1"));
        both(&mut a, &mut b, Event::Playing { catalog_id: "c1".into(), position: 0.0, duration: 200.0, first_audio_ms: None });
        both(&mut a, &mut b, Event::Position { catalog_id: "c1".into(), position: 10.0, duration: 200.0 });
        assert_eq!(step(&mut a, &mut b, 'p', "previous past 3 s"), vec![Command::Seek { position: 0.0 }]);
        assert_eq!(step(&mut a, &mut b, 'p', "previous at the start")[0], play("c0"));
        assert_eq!(cur(&b), "c0");
        for i in 1..4 {
            assert_eq!(step(&mut a, &mut b, 'n', "next again")[0], play(&format!("c{i}")));
        }
        assert!(step(&mut a, &mut b, 'n', "next at the end").is_empty());
        assert_eq!(b.status(), Some("End of the queue"));

        // Stopped at the end of the queue: previous plays the song before.
        both(&mut a, &mut b, Event::Playing { catalog_id: "c3".into(), position: 0.0, duration: 200.0, first_audio_ms: None });
        both(&mut a, &mut b, Event::Ended { catalog_id: "c3".into() });
        assert_eq!(b.player().state, PlayState::Stopped);
        assert_eq!(step(&mut a, &mut b, 'p', "previous while stopped")[0], play("c2"));
    }

    #[test]
    fn a_media_key_storm_on_a_50000_song_queue_stays_fast() {
        // Largest plausible input: the whole 50,000-song library queued from the songs list
        // (the rest of it queued by the first key), then 10,000 presses as fast as a held key
        // or a scripted headset can send them.
        let mut a = app(50_000);
        play_songs_from(&mut a, 0);
        assert!(a.has_deferred(), "the rest of the library is queued once the frame is up");
        let t = Instant::now();
        media(&mut a, Mk::Next);
        assert_eq!(a.queue().len(), 50_000, "a media key finishes the deferred queue first");
        for _ in 1..5_000 {
            media(&mut a, Mk::Next);
        }
        for _ in 0..2_500 {
            media(&mut a, Mk::Previous);
        }
        for _ in 0..2_500 {
            media(&mut a, Mk::PlayPause);
        }
        let took = t.elapsed();
        assert_eq!(a.queue().pos(), Some(2_500));
        let id = cur(&a);
        let last_play = a.engine().sent.iter().rev().find(|c| matches!(c, Command::Play { .. }));
        assert_eq!(last_play, Some(&play(&id)), "the last Play is for the current song");
        assert!(took < Duration::from_millis(500), "10,000 media keys took {took:?}");
    }

    // ---- Apple Music catalogue search in the search view ----

    mod catalogue_search {
        use super::*;
        use crate::inbox::{inbox, Notifier, Update};
        use std::cell::RefCell;
        use std::rc::Rc;

        type Asked = Rc<RefCell<Vec<String>>>;

        /// An app of `n` library songs with a catalogue search hooked up: what it was asked, and a
        /// notifier into its (real) inbox.
        fn hooked(n: usize) -> (TestApp, Asked, Notifier) {
            let mut a = app(n);
            let asked: Asked = Rc::default();
            let log = asked.clone();
            a.set_catalog_search(move |q| log.borrow_mut().push(q));
            let (notifier, inbox) = inbox();
            a.set_inbox(inbox);
            (a, asked, notifier)
        }

        fn apple(i: usize) -> Song {
            Song {
                catalog_id: Some(format!("a{i}")),
                name: format!("Apple Song {i:02}"),
                artist: "Someone Else".into(),
                album: "Elsewhere".into(),
                duration_ms: 180_000,
                ..Song::default()
            }
        }

        fn apples(n: usize) -> Vec<Song> {
            (0..n).map(apple).collect()
        }

        fn deliver(a: &mut TestApp, n: &Notifier, query: &str, songs: Vec<Song>) {
            n.send(Update::CatalogResults { query: query.into(), songs });
            a.poll_inbox();
        }

        fn fail(a: &mut TestApp, n: &Notifier, query: &str, message: &str) {
            n.send(Update::CatalogFailed { query: query.into(), message: message.into() });
            a.poll_inbox();
        }

        fn ids(songs: &[Song]) -> Vec<String> {
            songs.iter().map(|s| s.catalog_id.clone().unwrap_or_default()).collect()
        }

        fn selected_id(a: &TestApp) -> Option<String> {
            a.search.song_at(a.search.cursor.selected).and_then(|s| s.catalog_id.clone())
        }

        #[test]
        fn every_query_change_asks_the_catalogue_once_and_short_queries_never() {
            let (mut a, asked, _n) = hooked(30);
            ch(&mut a, 's');
            assert!(asked.borrow().is_empty(), "one character is never searched");
            assert_eq!(a.catalog_state(), &CatalogState::Off);
            ch(&mut a, 'o');
            assert_eq!(*asked.borrow(), ["so"]);
            assert_eq!(a.catalog_state(), &CatalogState::Pending);
            // One batch of keys (a paste, fast typing) is one query change.
            batch(&mut a, [KeyCode::Char('n'), KeyCode::Char('g')]);
            a.prepare();
            assert_eq!(*asked.borrow(), ["so", "song"]);
            // Outer spaces and case make the same search: not asked again, still waiting.
            ch(&mut a, ' ');
            a.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
            a.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
            ch(&mut a, 'S');
            assert_eq!(a.search_query(), "Song ");
            assert_eq!(*asked.borrow(), ["so", "song"]);
            assert_eq!(a.catalog_state(), &CatalogState::Pending);
            key(&mut a, KeyCode::End);
            for _ in 0..3 {
                key(&mut a, KeyCode::Backspace);
            }
            assert_eq!(a.search_query(), "So");
            assert_eq!(*asked.borrow(), ["so", "song", "Son", "So"], "the query as typed");
            key(&mut a, KeyCode::Backspace);
            assert_eq!(a.catalog_state(), &CatalogState::Off, "too short: no section");
            a.handle_key(ctrl('u'));
            typed(&mut a, "  x  ");
            assert_eq!(a.catalog_state(), &CatalogState::Off);
            assert_eq!(asked.borrow().len(), 4, "short queries never reach the catalogue search");

            // Without a catalogue search hooked up, search is the library's only.
            let mut plain = app(30);
            typed(&mut plain, "song");
            assert_eq!(plain.catalog_state(), &CatalogState::Off);
            assert_eq!(plain.search.row_count(), plain.search_results().len());
            // Hooked up later: the query in the box is searched on the next pass.
            let late: Asked = Rc::default();
            let log = late.clone();
            plain.set_catalog_search(move |q| log.borrow_mut().push(q));
            plain.prepare();
            assert_eq!(*late.borrow(), ["song"]);
            assert_eq!(plain.catalog_state(), &CatalogState::Pending);
        }

        #[test]
        fn an_answer_for_a_query_that_is_no_longer_current_is_ignored() {
            let (mut a, _asked, n) = hooked(30);
            typed(&mut a, "song 0");
            typed(&mut a, "1");
            a.take_dirty();
            deliver(&mut a, &n, "song 0", apples(3));
            fail(&mut a, &n, "song 0", "offline");
            assert_eq!(a.catalog_state(), &CatalogState::Pending);
            assert!(a.catalog_results().is_empty());
            assert!(!a.take_dirty(), "a stale answer changes nothing on screen");
            // The current query's answer, whatever its case and spaces.
            deliver(&mut a, &n, " SONG 01 ", apples(3));
            assert_eq!(a.catalog_state(), &CatalogState::Ready);
            assert_eq!(ids(a.catalog_results()), ["a0", "a1", "a2"]);
            assert!(a.take_dirty());
            // The same answer again (the worker's cache) is not news.
            deliver(&mut a, &n, "song 01", apples(5));
            assert_eq!(a.catalog_results().len(), 3);
            assert!(!a.take_dirty());

            // An answer for the query on screen while the box was edited and not yet searched.
            typed(&mut a, "x");
            a.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
            deliver(&mut a, &n, "song 01x", apples(2));
            assert_eq!(a.catalog_state(), &CatalogState::Pending, "the box says \"song 01xy\" already");
            a.prepare();
            assert_eq!(a.catalog_state(), &CatalogState::Pending);
            assert!(a.catalog_results().is_empty());
            // An idle app with an inbox stays idle.
            a.take_dirty();
            for _ in 0..1000 {
                a.poll_inbox();
                a.prepare();
            }
            assert!(!a.take_dirty());
        }

        #[test]
        fn apple_music_songs_already_among_the_library_results_are_dropped() {
            let (mut a, asked, n) = hooked(30);
            typed(&mut a, "song 01");
            let before = asked.borrow().len();
            assert_eq!(ids(a.search_results()), ["c1", "c10", "c11", "c12", "c13", "c14", "c15", "c16", "c17", "c18", "c19"]);
            let mut ours = song(10, true);
            ours.name = "Song 010 (Apple Music's own name)".into();
            let answer = vec![ours, apple(1), song(19, true), apple(2), song(25, true)];
            deliver(&mut a, &n, "song 01", answer);
            assert_eq!(ids(a.catalog_results()), ["a1", "a2", "c25"], "c25 is not among the library results");
            assert_eq!(a.search.catalog.found(), 5);
            // The library reloads (a sync finished): same query, so no new search, and the
            // answer is filtered again against the new results.
            a.invalidate_library();
            a.prepare();
            assert_eq!(asked.borrow().len(), before);
            assert_eq!(a.catalog_state(), &CatalogState::Ready);
            assert_eq!(ids(a.catalog_results()), ["a1", "a2", "c25"]);
        }

        #[test]
        fn the_cursor_moves_through_both_sections_as_one_list_and_steps_over_the_header() {
            let (mut a, _asked, n) = hooked(30);
            typed(&mut a, "song 01");
            deliver(&mut a, &n, "song 01", apples(3));
            // 11 library rows (0 to 10), the header (11), 3 Apple Music rows (12 to 14).
            assert_eq!(a.search.row_count(), 15);
            assert_eq!(a.search.header_row(), Some(11));
            key(&mut a, KeyCode::Esc);
            for _ in 0..10 {
                ch(&mut a, 'j');
            }
            assert_eq!(selected_id(&a).as_deref(), Some("c19"), "the last library song");
            ch(&mut a, 'j');
            assert_eq!(a.search.cursor.selected, 12, "over the header");
            assert_eq!(selected_id(&a).as_deref(), Some("a0"));
            ch(&mut a, 'k');
            assert_eq!(selected_id(&a).as_deref(), Some("c19"), "and back over it");
            ch(&mut a, 'G');
            assert_eq!(selected_id(&a).as_deref(), Some("a2"));
            ch(&mut a, 'g');
            assert_eq!(a.search.cursor.selected, 0);
            key(&mut a, KeyCode::PageDown);
            assert_eq!(a.search.cursor.selected, 10);
            key(&mut a, KeyCode::PageDown);
            assert_eq!(a.search.cursor.selected, 14);
            key(&mut a, KeyCode::PageUp);
            assert_eq!(a.search.cursor.selected, 4);
            for _ in 0..3 {
                ch(&mut a, 'k');
            }
            key(&mut a, KeyCode::PageDown); // from row 1 to the header: goes on below it
            assert_eq!(a.search.cursor.selected, 12);

            // Apple Music found nothing more: the header is the last row and End stops above it.
            let (mut b, _asked, n) = hooked(30);
            typed(&mut b, "song 01");
            deliver(&mut b, &n, "song 01", vec![song(12, true)]);
            assert!(b.catalog_results().is_empty());
            key(&mut b, KeyCode::Esc);
            ch(&mut b, 'G');
            assert_eq!(selected_id(&b).as_deref(), Some("c19"));

            // No library results: the cursor waits on the header, then moves to the first Apple
            // Music song when the answer comes, and Up or Home stay on the songs.
            let (mut c, _asked, n) = hooked(30);
            typed(&mut c, "zz top");
            assert!(c.search_results().is_empty());
            assert_eq!(c.search.row_count(), 1);
            deliver(&mut c, &n, "zz top", apples(2));
            assert_eq!(selected_id(&c).as_deref(), Some("a0"));
            key(&mut c, KeyCode::Esc);
            ch(&mut c, 'k');
            assert_eq!(selected_id(&c).as_deref(), Some("a0"));
            ch(&mut c, 'j');
            ch(&mut c, 'g');
            assert_eq!(selected_id(&c).as_deref(), Some("a0"));
        }

        #[test]
        fn enter_on_an_apple_music_song_plays_it_queues_its_section_and_leaves_the_box() {
            let (mut a, _asked, n) = hooked(30);
            typed(&mut a, "song 01");
            deliver(&mut a, &n, "song 01", apples(5));
            sent(&mut a);
            // Down from the box: 10 library rows, over the header, one more.
            for _ in 0..12 {
                key(&mut a, KeyCode::Down);
            }
            assert!(a.search_focused());
            assert_eq!(selected_id(&a).as_deref(), Some("a1"));
            key(&mut a, KeyCode::Enter);
            assert_eq!(cur(&a), "a1");
            let queue: Vec<_> = a.queue().entries().iter().map(|e| e.song.catalog_id.clone().unwrap()).collect();
            assert_eq!(queue, ["a1", "a2", "a3", "a4"], "the rest of its own section");
            assert_eq!(sent(&mut a), vec![play("a1"), prefetch(&["a2", "a3"])]);
            assert!(!a.search_focused(), "playing a result leaves the box");
            assert_eq!(a.queue().current().unwrap().name, "Apple Song 01");

            // Enter on a library song queues the library results only.
            ch(&mut a, 'g');
            for _ in 0..9 {
                ch(&mut a, 'j');
            }
            key(&mut a, KeyCode::Enter);
            let queue: Vec<_> = a.queue().entries().iter().map(|e| e.song.catalog_id.clone().unwrap()).collect();
            assert_eq!(queue, ["c18", "c19"]);
            // And `a` adds an Apple Music song like any other.
            ch(&mut a, 'G');
            ch(&mut a, 'a');
            assert_eq!(a.queue().entries().last().and_then(|e| e.song.catalog_id.clone()).as_deref(), Some("a4"));
        }

        #[test]
        fn the_apple_music_song_under_the_cursor_is_prefetched() {
            let (mut a, _asked, n) = hooked(30);
            a.on_engine_event(Event::Ready { startup_ms: 1 });
            a.enable_highlight_prefetch();
            typed(&mut a, "zz top");
            sent(&mut a);
            // The answer moves the cursor onto the first Apple Music song.
            deliver(&mut a, &n, "zz top", apples(3));
            assert_eq!(sent(&mut a), vec![prefetch(&["a0"])]);
            key(&mut a, KeyCode::Down);
            assert_eq!(sent(&mut a), vec![prefetch(&["a1"])]);
            // With library results above, the cursor stays on them when the answer comes.
            a.handle_key(ctrl('u'));
            typed(&mut a, "song 01");
            sent(&mut a);
            deliver(&mut a, &n, "song 01", apples(3));
            assert!(sent(&mut a).is_empty(), "the cursor did not move: {:?}", a.search.cursor);
            assert_eq!(selected_id(&a).as_deref(), Some("c1"));
        }

        #[test]
        fn a_failure_shows_its_reason_in_the_section_not_on_the_status_line() {
            let (mut a, _asked, n) = hooked(30);
            typed(&mut a, "song 01");
            fail(&mut a, &n, "song 01", "offline\r\nfor now");
            assert_eq!(a.catalog_state(), &CatalogState::Failed("offline  for now".into()));
            assert_eq!(a.status(), None);
            // An answer still wins over the failure; a failure never replaces an answer.
            deliver(&mut a, &n, "song 01", apples(2));
            assert_eq!(a.catalog_state(), &CatalogState::Ready);
            fail(&mut a, &n, "song 01", "Apple Music did not answer");
            assert_eq!(a.catalog_state(), &CatalogState::Ready);
            assert_eq!(a.catalog_results().len(), 2);
            // A long reason is cut to one short line.
            typed(&mut a, "2");
            fail(&mut a, &n, "song 012", &"x".repeat(500));
            assert!(matches!(a.catalog_state(), CatalogState::Failed(m) if m.len() == 80));
            assert_eq!(a.status(), None);
        }

        #[test]
        fn a_failed_search_is_asked_again_when_the_library_reloads_or_the_query_is_touched() {
            let (mut a, asked, n) = hooked(30);
            typed(&mut a, "song 01");
            fail(&mut a, &n, "song 01", "offline");
            assert_eq!(a.catalog_state(), &CatalogState::Failed("offline".into()));
            let before = asked.borrow().len();
            // A sync finished (the network is back): same query, but the failed search is asked
            // again and the section waits for it.
            n.send(crate::Update::LibraryChanged("Library up to date".into()));
            a.poll_inbox();
            a.prepare();
            assert_eq!(asked.borrow().len(), before + 1);
            assert_eq!(asked.borrow().last().map(String::as_str), Some("song 01"));
            assert_eq!(a.catalog_state(), &CatalogState::Pending);
            deliver(&mut a, &n, "song 01", apples(2));
            assert_eq!(a.catalog_state(), &CatalogState::Ready);
            // An answer is kept: another reload asks nothing.
            a.invalidate_library();
            a.prepare();
            assert_eq!(asked.borrow().len(), before + 1);

            // Failed again on a new query: a key that leaves the search the same (a trailing
            // space) asks again too, but a pending search is never asked twice.
            typed(&mut a, "2");
            assert_eq!(asked.borrow().len(), before + 2);
            fail(&mut a, &n, "song 012", "Apple Music did not answer");
            ch(&mut a, ' ');
            assert_eq!(asked.borrow().len(), before + 3);
            assert_eq!(asked.borrow().last().map(String::as_str), Some("song 012 "));
            assert_eq!(a.catalog_state(), &CatalogState::Pending);
            ch(&mut a, ' ');
            a.invalidate_library();
            a.prepare();
            assert_eq!(asked.borrow().len(), before + 3, "still waiting: not asked again");
        }

        #[test]
        fn a_storm_of_answers_over_a_50000_song_library_stays_fast() {
            // Largest plausible input: the 50,000-song library with a query that fills the
            // library results, then 1,000 answers queued at once (999 for older queries, the
            // last for the current one), 25 songs each, as a slow loop pass could find them.
            let (mut a, asked, n) = hooked(50_000);
            typed(&mut a, "song 1");
            assert_eq!(a.search_results().len(), SEARCH_LIMIT);
            let current = a.search_query().to_string();
            for i in 0..999 {
                let songs = (0..25).map(|j| apple(i * 25 + j)).collect();
                n.send(Update::CatalogResults { query: format!("song 1{i}"), songs });
            }
            // The current answer: 25 songs, 10 of them already among the library results.
            let mut last: Vec<Song> = (0..15).map(apple).collect();
            last.extend(a.search_results()[..10].iter().cloned());
            n.send(Update::CatalogResults { query: current.clone(), songs: last });
            let t = Instant::now();
            a.poll_inbox();
            let took = t.elapsed();
            assert_eq!(a.catalog_results().len(), 15);
            assert_eq!(a.search.row_count(), SEARCH_LIMIT + 1 + 15);
            // Then the slowest navigation there is: to the bottom and back, a thousand times.
            key(&mut a, KeyCode::Esc);
            let t2 = Instant::now();
            for _ in 0..1000 {
                ch(&mut a, 'G');
                ch(&mut a, 'g');
            }
            let nav = t2.elapsed();
            assert_eq!(*asked.borrow(), ["so", "son", "song", "song 1"]);
            assert!(took < Duration::from_millis(20), "1,000 answers took {took:?}");
            assert!(nav < Duration::from_millis(100), "2,000 jumps took {nav:?}");
        }
    }

    // ---- engine failures: fatal errors and hung engines ----

    mod engine_failures {
        use super::*;
        use crate::engine::{HUNG, POSITION_LIMIT};

        const REFUSED: &str = prestissimo_protocol::SIGN_IN_REFUSED;

        #[test]
        fn not_signed_in_opens_apples_window_once_and_a_sign_in_plays_the_song_on() {
            use std::cell::Cell;
            use std::rc::Rc;
            let opened = Rc::new(Cell::new(0));
            let mut a = live_app(10);
            {
                let opened = opened.clone();
                a.set_sign_in(move || opened.set(opened.get() + 1));
            }
            play_songs_from(&mut a, 0);
            sent(&mut a);
            a.on_engine_event(Event::Loading { catalog_id: "c0".into() });
            a.on_engine_event(fatal(REFUSED));
            // The engine always exits after a fatal error.
            a.on_engine_event(Event::Exiting { reason: "Apple Music refused the sign-in token (HTTP 401)".into() });
            assert_eq!(opened.get(), 1, "the window opens by itself");
            assert!(a.sign_in_open());
            assert!(a.status().unwrap().contains("sign-in window is open"));
            // The warm-up or a second failure while it is open does not open another.
            a.on_engine_event(fatal(prestissimo_protocol::SIGN_IN_MISSING));
            assert_eq!(opened.get(), 1);
            let _ = sent(&mut a);
            // Signed in: the song that stopped for it plays on.
            a.sign_in_finished(crate::signin::Finished::SignedIn);
            assert!(!a.sign_in_open());
            assert_eq!(a.status(), Some("Signed in to Apple Music."));
            assert!(sent(&mut a).iter().any(|c| matches!(c, Command::Play { .. })), "the song plays on");
        }

        #[test]
        fn a_closed_sign_in_window_opens_again_only_on_the_users_next_play() {
            use std::cell::Cell;
            use std::rc::Rc;
            let opened = Rc::new(Cell::new(0));
            let mut a = live_app(10);
            {
                let opened = opened.clone();
                a.set_sign_in(move || opened.set(opened.get() + 1));
            }
            a.on_engine_event(fatal(prestissimo_protocol::SIGN_IN_MISSING));
            assert_eq!(opened.get(), 1);
            a.sign_in_finished(crate::signin::Finished::Declined);
            assert!(a.status().unwrap().contains("play something to sign in"));
            // Another refusal (a background warm-up, say) stays quiet.
            a.on_engine_event(fatal(REFUSED));
            assert_eq!(opened.get(), 1, "no window storm after a decline");
            // The user plays: the next refusal opens it again.
            play_songs_from(&mut a, 0);
            a.on_engine_event(fatal(REFUSED));
            assert_eq!(opened.get(), 2);
        }

        #[test]
        fn other_fatal_errors_never_open_the_sign_in_window() {
            use std::cell::Cell;
            use std::rc::Rc;
            let opened = Rc::new(Cell::new(0));
            let mut a = live_app(10);
            {
                let opened = opened.clone();
                a.set_sign_in(move || opened.set(opened.get() + 1));
            }
            a.on_engine_event(fatal("PlayReady is not available on this PC"));
            assert_eq!(opened.get(), 0);
            assert_eq!(a.status(), Some("PlayReady is not available on this PC"));
        }

        fn fatal(message: &str) -> Event {
            Event::Error { catalog_id: None, message: message.into(), fatal: true }
        }

        #[test]
        fn background_messages_never_replace_a_fatal_error_until_the_user_acts() {
            let (n, inbox) = crate::inbox::inbox();
            let mut a = live_app(10);
            a.set_inbox(inbox);
            a.on_engine_event(fatal(REFUSED));
            n.send(crate::Update::LibraryChanged("Library up to date".into()));
            n.send(crate::Update::Status("Media keys are unavailable: x".into()));
            a.poll_inbox();
            assert_eq!(a.status(), Some(REFUSED), "the fatal message stays");
            // The user acts: the line clears, and later background messages show again.
            ch(&mut a, 'j');
            assert_eq!(a.status(), None);
            n.send(crate::Update::LibraryChanged("Library up to date".into()));
            a.poll_inbox();
            assert_eq!(a.status(), Some("Library up to date"));
        }

        /// An app as `main` runs it: warming the engine and prefetching the song under the
        /// cursor, with the engine up.
        fn live_app(n: usize) -> TestApp {
            let mut a = app(n);
            a.enable_auto_warm();
            a.on_engine_event(Event::Ready { startup_ms: 1 });
            a.enable_highlight_prefetch();
            sent(&mut a);
            a
        }

        /// What an app sends by itself while the user does nothing but look around: views,
        /// cursor moves, ticks, a search, and long after the warm-up pause.
        fn look_around(a: &mut TestApp) -> Vec<Command> {
            let mut out = Vec::new();
            for _ in 0..3 {
                a.last_warm = None; // as if WARM_RETRY had passed
                unfocus(a);
                for code in [KeyCode::Char('2'), KeyCode::Char('j'), KeyCode::Char('j'), KeyCode::Char('3'), KeyCode::Char('4'), KeyCode::Char('2'), KeyCode::Char('k')] {
                    key(a, code);
                }
                a.on_tick(Instant::now() + Duration::from_secs(60));
                key(a, KeyCode::Char('/'));
                typed(a, "song");
                out.extend(sent(a));
            }
            out
        }

        #[test]
        fn a_refused_token_stops_the_load_and_nothing_is_sent_until_the_user_plays() {
            let mut a = live_app(5);
            play_songs_from(&mut a, 0);
            sent(&mut a);
            a.on_engine_event(Event::Loading { catalog_id: "c0".into() });
            a.on_engine_event(fatal(REFUSED));
            assert_eq!(a.status(), Some(REFUSED));
            assert_eq!(a.player().state, PlayState::Paused, "playback stops");
            assert_eq!(a.player().shown, 0.0);
            // The engine exits right after: no restart, though the song was loading.
            a.on_engine_event(Event::Exiting { reason: "Apple Music refused the sign-in token (HTTP 401)".into() });
            assert!(sent(&mut a).is_empty(), "a refused token must not restart the engine");
            assert!(!a.engine_alive());
            assert_eq!(a.status(), Some(REFUSED), "the message stays until the user acts");
            // Stale reports about the song change nothing either (no advance on an Ended).
            a.on_engine_event(Event::Ended { catalog_id: "c0".into() });
            a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 3.0, duration: 200.0 });
            assert_eq!(cur(&a), "c0");
            assert_eq!(a.player().state, PlayState::Paused);
            assert_eq!(a.status(), Some(REFUSED));
            assert!(sent(&mut a).is_empty());

            // No warm-up, no prefetch of the song under the cursor, whatever the user looks at.
            assert_eq!(look_around(&mut a), Vec::<Command>::new());

            // The user plays: that Play goes out (a fresh engine reads the token again), and the
            // app may act on its own again afterwards.
            unfocus(&mut a);
            ch(&mut a, '5');
            key(&mut a, KeyCode::Char('g'));
            sent(&mut a);
            ch(&mut a, ' ');
            let cmds = sent(&mut a);
            assert_eq!(cmds.first(), Some(&play("c0")), "{cmds:?}");
            assert_eq!(a.player().state, PlayState::Loading);
            // The app acts on its own again: an engine lost while loading is restarted.
            a.on_engine_event(Event::Exiting { reason: "crash".into() });
            assert_eq!(sent(&mut a).first(), Some(&play("c0")), "automatic restarts work again after the user's Play");
        }

        #[test]
        fn a_fatal_error_while_playing_stops_there_and_space_plays_on_from_there() {
            let mut a = live_app(5);
            play_songs_from(&mut a, 0);
            playing(&mut a, "c0", 40.0);
            a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: 42.0, duration: 200.0 });
            sent(&mut a);
            // Found out on another song's preparation: it still stops everything.
            a.on_engine_event(Event::Error { catalog_id: Some("c2".into()), message: REFUSED.into(), fatal: true });
            a.on_engine_event(Event::Exiting { reason: "Apple Music refused the sign-in token (HTTP 403)".into() });
            assert_eq!(a.player().state, PlayState::Paused);
            assert_eq!(a.player().shown, 42.0);
            assert!(!a.wants_tick(), "no 4 Hz timer once stopped");
            assert_eq!(a.status(), Some(REFUSED));
            a.on_tick(Instant::now() + Duration::from_secs(5));
            assert_eq!(a.status(), Some(REFUSED), "the tick does not replace it");
            assert_eq!(look_around(&mut a), Vec::<Command>::new());
            // A media key is the user too: Play goes out, from where it stopped.
            a.handle_media_key(crate::inbox::MediaKey::Play);
            let cmds = sent(&mut a);
            assert_eq!(cmds.first(), Some(&Command::Play { catalog_id: "c0".into(), position: Some(42.0) }), "{cmds:?}");
        }

        #[test]
        fn a_refused_token_found_by_the_warm_up_never_warms_again_by_itself() {
            let mut a = app(5);
            a.enable_auto_warm();
            assert_eq!(sent(&mut a), vec![warm("c0")]);
            // A fresh engine reports the refused token at start-up, and exits.
            a.on_engine_event(fatal(REFUSED));
            a.on_engine_event(Event::Exiting { reason: "Apple Music refused the sign-in token (HTTP 401)".into() });
            assert_eq!(a.player().state, PlayState::Stopped);
            assert_eq!(a.status(), Some(REFUSED));
            assert!(look_around(&mut a).is_empty(), "every warm-up would start an engine that asks Apple again");
            // The link could not even start the engine: the same (prestissimo-engine missing, say).
            let mut b = app(5);
            b.enable_auto_warm();
            sent(&mut b);
            b.on_engine_event(fatal("starting the engine C:\\x\\prestissimo-engine.exe: program not found"));
            b.on_engine_event(Event::Exiting { reason: "the engine did not start".into() });
            assert!(look_around(&mut b).is_empty());
        }

        #[test]
        fn an_error_about_one_song_halts_nothing() {
            let mut a = live_app(5);
            play_songs_from(&mut a, 0);
            sent(&mut a);
            a.on_engine_event(Event::Error { catalog_id: Some("c0".into()), message: "license HTTP 500: busy".into(), fatal: false });
            assert_eq!(a.player().state, PlayState::Stopped);
            assert!(a.status().unwrap().starts_with("Playback error: "));
            a.on_engine_event(Event::Exiting { reason: "idle for 600 s".into() });
            let cmds = look_around(&mut a);
            assert!(cmds.iter().any(|c| matches!(c, Command::Warm { .. })), "warming goes on after a per-song error: {cmds:?}");
        }

        #[test]
        fn an_engine_killed_as_hung_mid_song_is_restarted_once_from_where_it_was() {
            let mut a = app(3);
            play_songs_from(&mut a, 0);
            let t0 = Instant::now();
            a.on_engine_event_at(Event::Playing { catalog_id: "c0".into(), position: 0.0, duration: 200.0, first_audio_ms: None }, t0);
            a.on_engine_event_at(Event::Position { catalog_id: "c0".into(), position: 30.0, duration: 200.0 }, t0);
            sent(&mut a);
            // The watchdog kills it a position limit after its last report: far past the window
            // in which an engine's own exit counts as mid-song, but a hang is mid-song.
            let killed = t0 + POSITION_LIMIT;
            a.on_engine_event_at(Event::Exiting { reason: HUNG.into() }, killed);
            assert_eq!(sent(&mut a), vec![Command::Play { catalog_id: "c0".into(), position: Some(30.0) }, prefetch(&["c1", "c2"])]);
            // Hung again: once is enough.
            a.on_engine_event_at(Event::Playing { catalog_id: "c0".into(), position: 30.0, duration: 200.0, first_audio_ms: None }, killed);
            a.on_engine_event_at(Event::Exiting { reason: HUNG.into() }, killed + POSITION_LIMIT);
            assert!(sent(&mut a).is_empty(), "only one automatic restart");
            assert_eq!(a.player().state, PlayState::Paused);
            let status = a.status().unwrap();
            assert!(status.contains("hung") && status.contains("press space"), "{status}");

            // An engine that ends by itself as long after its last report is still not restarted.
            let mut b = app(3);
            play_songs_from(&mut b, 0);
            b.on_engine_event_at(Event::Playing { catalog_id: "c0".into(), position: 30.0, duration: 200.0, first_audio_ms: None }, t0);
            sent(&mut b);
            b.on_engine_event_at(Event::Exiting { reason: "engine process ended".into() }, killed);
            assert!(sent(&mut b).is_empty());
        }

        #[test]
        fn a_play_the_engine_never_answered_is_restarted_once() {
            let mut a = app(3);
            play_songs_from(&mut a, 1);
            sent(&mut a);
            a.on_engine_event(Event::Exiting { reason: HUNG.into() });
            assert_eq!(sent(&mut a), vec![play("c1"), prefetch(&["c2"])]);
            a.on_engine_event(Event::Exiting { reason: HUNG.into() });
            assert!(sent(&mut a).is_empty());
            assert_eq!(a.player().state, PlayState::Paused);
        }

        #[test]
        fn budget_a_halted_player_over_50000_songs_stays_silent_and_fast() {
            // Largest plausible input: a 50,000-song library, the token refused, then a long
            // session of looking around (5,000 cursor moves with highlight prefetch on, view
            // switches, ticks) and 5,000 stale reports from the departed engine.
            let mut a = live_app(50_000);
            play_songs_from(&mut a, 0);
            a.run_deferred();
            sent(&mut a);
            a.on_engine_event(fatal(REFUSED));
            a.on_engine_event(Event::Exiting { reason: "Apple Music refused the sign-in token (HTTP 401)".into() });
            let t = Instant::now();
            for i in 0..5_000 {
                a.last_warm = None;
                key(&mut a, if i % 1000 < 500 { KeyCode::Char('j') } else { KeyCode::Char('k') });
                if i % 500 == 0 {
                    key(&mut a, KeyCode::Char('3'));
                    key(&mut a, KeyCode::Char('2'));
                }
                a.on_tick(Instant::now());
                a.on_engine_event(Event::Position { catalog_id: "c0".into(), position: i as f64, duration: 200.0 });
            }
            let took = t.elapsed();
            assert!(sent(&mut a).is_empty(), "a halted player sent commands by itself");
            assert_eq!(a.player().state, PlayState::Paused);
            assert!(took < Duration::from_secs(2), "5,000 keys over 50,000 songs took {took:?}");
        }
    }
}

