//! The "more" menus of Apple Music on the web (PARITY ACTIONS track). `.` opens a menu of actions
//! for whatever is under the cursor (a song, album, playlist, artist or station, in any list,
//! search section, queue or shelf) or, with nothing selected, for the playing song. Arrow keys
//! and Enter pick, Esc closes.
//!
//! The choices show only where they apply ([`choices`]): Play Next, Play Last, Favourite or
//! Remove from Favourites, Suggest Less, Add to Library or Delete from Library (confirmed
//! first), Add to Playlist (a picker of the editable library playlists plus New Playlist, which
//! asks for a name on one line), Go to Artist, Go to Album, Create Station, View Credits (a
//! scrollable overlay) and Copy Link.
//!
//! Whatever needs Apple Music goes to the actions worker ([`start`]) as a [`Request`]: a channel
//! send, never a wait. The worker has its own Apple Music client, created the first time it is
//! needed. Its answers come back through the inbox as [`Update::ActionDone`] (a status line
//! message; `library_changed` syncs the library again in the background) and
//! [`Update::SongRating`]. Answers that carry data (credits, a page to open, a station to play,
//! the songs of an album to queue) wait in a channel of their own ([`Outcome`]); the worker sends
//! an `ActionDone` after them, and the app takes them in when it arrives.
//!
//! Ratings are cached for the session: the songs on screen are asked about in batches (Apple's
//! ratings endpoints take many ids at once), each song once, and a rating change updates the
//! cache. Favourite songs show a heart in song lists and in the now-playing bar.
//!
//! Also here: `m` mutes and unmutes (the volume comes back as it was), shown in the now-playing
//! bar instead of the volume.
//!
//! This module is a child of `app` (it works on the app's own state, as `app.rs` does); the
//! crate root re-exports it as `crate::actions`.

use super::{playable, App, Cursor, View};
use crate::catalog::Catalog;
use crate::engine::EngineLink;
use crate::inbox::{Notifier, Update};
use crossterm::event::KeyCode;
use prestissimo_apple::browse::{share_url, Credit, Item, Rating, Show, Station};
use prestissimo_apple::{Playlist, Song};
use prestissimo_protocol::Command;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Ids per ratings request.
pub const RATINGS_BATCH: usize = 50;
/// After a ratings read failed (offline, say), the songs on screen are not asked about again for
/// this long. No timer runs for it: the first key after it asks again.
pub const RATINGS_RETRY: Duration = Duration::from_secs(30);
/// The longest playlist name the name input takes, in characters.
pub const NAME_LIMIT: usize = 100;

// ---------------------------------------------------------------------------------------------
// What a menu is about, and what it offers
// ---------------------------------------------------------------------------------------------

/// What a menu acts on.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub item: Item,
    /// Nothing was selected, so the menu is for the playing song.
    pub now_playing: bool,
}

/// One entry of the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    PlayNext,
    PlayLast,
    Favourite,
    /// Remove from Favourites.
    Unfavourite,
    SuggestLess,
    AddToLibrary,
    DeleteFromLibrary,
    AddToPlaylist,
    GoToArtist,
    GoToAlbum,
    CreateStation,
    ViewCredits,
    CopyLink,
    /// Pins a library item to the top of the library (the Pins shelf on Recently Added).
    Pin,
    Unpin,
    /// Opens a browse category's or a radio show's page.
    Open,
}

impl Choice {
    pub fn label(self) -> &'static str {
        match self {
            Choice::PlayNext => "Play Next",
            Choice::PlayLast => "Play Last",
            Choice::Favourite => "Favourite",
            Choice::Unfavourite => "Remove from Favourites",
            Choice::SuggestLess => "Suggest Less",
            Choice::AddToLibrary => "Add to Library",
            Choice::DeleteFromLibrary => "Delete from Library",
            Choice::AddToPlaylist => "Add to Playlist",
            Choice::GoToArtist => "Go to Artist",
            Choice::GoToAlbum => "Go to Album",
            Choice::CreateStation => "Create Station",
            Choice::ViewCredits => "View Credits",
            Choice::CopyLink => "Copy Link",
            Choice::Pin => "Pin",
            Choice::Unpin => "Unpin",
            Choice::Open => "Open",
        }
    }
}

/// The kinds of item whose ratings are read (each has its own ratings endpoint).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rated {
    Song,
    Album,
    Playlist,
    /// A Favourite artist (SEARCH track): read like the others, set through the favourites.
    Artist,
}

fn nonempty(id: Option<&str>) -> Option<&str> {
    id.filter(|s| !s.trim().is_empty())
}

/// The name an item goes by.
pub fn item_name(item: &Item) -> &str {
    match item {
        Item::Song(s) => &s.name,
        Item::Album(a) => &a.name,
        Item::Playlist(p) => &p.name,
        Item::Artist(a) => &a.name,
        Item::Station(s) => &s.name,
        Item::Category(c) => &c.name,
        Item::Show(s) => &s.name,
    }
}

/// "Song", "Album", "Playlist", "Artist" or "Station".
pub fn kind_name(item: &Item) -> &'static str {
    match item {
        Item::Song(_) => "Song",
        Item::Album(_) => "Album",
        Item::Playlist(_) => "Playlist",
        Item::Artist(_) => "Artist",
        Item::Station(_) => "Station",
        Item::Category(_) => "Category",
        Item::Show(s) if s.episode => "Episode",
        Item::Show(_) => "Radio show",
    }
}

/// A line about an item under its name: the artist of a song or album, a playlist's curator,
/// a station's subtitle.
pub fn item_detail(item: &Item) -> &str {
    match item {
        Item::Song(s) => &s.artist,
        Item::Album(a) => &a.artist,
        Item::Playlist(p) => p.curator.as_deref().unwrap_or(""),
        Item::Artist(_) => "",
        Item::Station(s) => &s.subtitle,
        Item::Category(_) => "",
        Item::Show(s) => &s.subtitle,
    }
}

/// An item's catalogue id and library id (either may be missing).
fn ids(item: &Item) -> (Option<&str>, Option<&str>) {
    let (catalog, library) = match item {
        Item::Song(s) => (s.catalog_id.as_deref(), s.library_id.as_deref()),
        Item::Album(a) => (a.catalog_id.as_deref(), a.library_id.as_deref()),
        Item::Playlist(p) => (p.catalog_id.as_deref(), p.library_id.as_deref()),
        Item::Artist(a) => (a.catalog_id.as_deref(), a.library_id.as_deref()),
        Item::Station(s) => (Some(s.id.as_str()), None),
        Item::Category(c) => (Some(c.id.as_str()), None),
        Item::Show(s) => (Some(s.id.as_str()), None),
    };
    (nonempty(catalog), nonempty(library))
}

/// The id a song's rating is cached and asked under: its catalogue id, else its library id.
pub fn song_key(song: &Song) -> Option<&str> {
    // A live station or an episode in the queue has no song rating.
    if song.catalog_id.as_deref().is_some_and(prestissimo_apple::radio::is_radio_id) {
        return None;
    }
    nonempty(song.catalog_id.as_deref()).or(nonempty(song.library_id.as_deref()))
}

/// Whether a queue entry is radio (a live station or an episode, by its `ra.` id): no song of
/// the catalogue or the library, so nothing is rated, added or linked as one.
pub fn radio_song(song: &Song) -> bool {
    song.catalog_id.as_deref().is_some_and(prestissimo_apple::radio::is_radio_id)
}

/// A radio queue entry as what it is: the live station (`live`) or the episode.
pub fn radio_item(song: &Song, live: bool) -> Item {
    let id = song.catalog_id.clone().unwrap_or_default();
    if live {
        let subtitle = if song.artist == "Live radio" { String::new() } else { song.artist.clone() };
        Item::Station(Station { id, name: song.name.clone(), subtitle, live: true, artwork: song.artwork.clone() })
    } else {
        Item::Show(Show {
            id,
            name: song.name.clone(),
            subtitle: song.artist.clone(),
            episode: true,
            artwork: song.artwork.clone(),
            duration_ms: (song.duration_ms > 0).then_some(song.duration_ms as u64),
        })
    }
}

/// Whether an item's rating can be read and set (songs, albums and playlists), and as what.
pub fn rated_kind(item: &Item) -> Option<Rated> {
    match item {
        // Radio in the queue has no rating.
        Item::Song(s) if radio_song(s) => None,
        Item::Song(_) => Some(Rated::Song),
        Item::Album(_) => Some(Rated::Album),
        Item::Playlist(_) => Some(Rated::Playlist),
        // Only an artist on Apple Music can be a Favourite.
        Item::Artist(a) if nonempty(a.catalog_id.as_deref()).is_some() => Some(Rated::Artist),
        Item::Artist(_) | Item::Station(_) | Item::Category(_) | Item::Show(_) => None,
    }
}

/// The id an item's rating is cached and asked under (songs, albums and playlists): its
/// catalogue id, else its library id.
pub fn rating_key(item: &Item) -> Option<String> {
    rated_kind(item)?;
    let (catalog, library) = ids(item);
    catalog.or(library).map(str::to_string)
}

/// The menu for `item`, whose rating is `rating`: only what applies to it, in the web app's
/// order. Songs, albums and playlists play next or last, are rated, added to or deleted from the
/// library (by whether the library holds them) and added to a playlist; with a catalogue id they
/// also lead to their artist (and a song to its album), start a station, show credits (songs) and
/// have a link. An artist leads to its page, starts a station and has a link (an artist known
/// only by name, from the library, leads to what the library holds of them); a station has a
/// link; a category or a radio show opens; an episode plays next or last. A radio entry of the
/// queue (a live station or an episode kept as a song) is never offered a song's choices.
pub fn choices(item: &Item, rating: Rating) -> Vec<Choice> {
    use Choice::*;
    let (catalog, library) = ids(item);
    let any_id = catalog.is_some() || library.is_some();
    let mut v = Vec::new();
    let common = |v: &mut Vec<Choice>, plays: bool| {
        if plays {
            v.extend([PlayNext, PlayLast]);
        }
        if any_id {
            v.push(if rating == Rating::Love { Unfavourite } else { Favourite });
            if rating != Rating::Dislike {
                v.push(SuggestLess);
            }
        }
        if library.is_some() {
            v.push(DeleteFromLibrary);
        } else if catalog.is_some() {
            v.push(AddToLibrary);
        }
        if any_id {
            v.push(AddToPlaylist);
        }
    };
    match item {
        // Normally shown as its station or episode (see App::action_target); should one come as a
        // song, an episode queues and a live broadcast has nothing.
        Item::Song(s) if radio_song(s) => {
            if s.duration_ms > 0 {
                v.extend([PlayNext, PlayLast]);
            }
        }
        Item::Song(s) => {
            common(&mut v, playable(s));
            if catalog.is_some() {
                v.extend([GoToArtist, GoToAlbum, CreateStation, ViewCredits, CopyLink]);
            }
        }
        Item::Album(_) => {
            common(&mut v, any_id);
            if catalog.is_some() {
                v.extend([GoToArtist, CreateStation, CopyLink]);
            }
        }
        Item::Playlist(_) => {
            common(&mut v, any_id);
            if catalog.is_some() {
                v.push(CopyLink);
            }
        }
        Item::Artist(a) => {
            if catalog.is_some() {
                // Favourite Artist, as on the web (an artist has no Suggest Less).
                v.push(if rating == Rating::Love { Unfavourite } else { Favourite });
                v.extend([GoToArtist, CreateStation, CopyLink]);
            } else if !a.name.trim().is_empty() {
                // Known by name only (a library artist in search): what the library holds.
                v.push(GoToArtist);
            }
        }
        Item::Station(_) => {
            if catalog.is_some() {
                v.push(CopyLink);
            }
        }
        // A browse category opens its page.
        Item::Category(_) => {
            if catalog.is_some() {
                v.push(Open);
            }
        }
        // An episode queues like a song; a show opens its page of episodes.
        Item::Show(s) => {
            if s.episode {
                v.extend([PlayNext, PlayLast]);
            } else if catalog.is_some() {
                v.push(Open);
            }
        }
    }
    v
}

/// The menu's choices with Pin or Unpin after them for what can be pinned (a library song,
/// album, playlist or artist), by whether it is `pinned`.
pub fn with_pin(mut choices: Vec<Choice>, item: &Item, pinned: bool) -> Vec<Choice> {
    if prestissimo_apple::pins::pin_id(item).is_some() {
        choices.push(if pinned { Choice::Unpin } else { Choice::Pin });
    }
    choices
}

/// What Copy Link puts on the clipboard for an item: its link on music.apple.com for the
/// account's storefront ([`share_url`]); None when it has none.
pub fn clipboard_text(item: &Item, storefront: &str) -> Option<String> {
    share_url(item, storefront).filter(|url| !url.trim().is_empty())
}

// ---------------------------------------------------------------------------------------------
// The menu and its dialogs
// ---------------------------------------------------------------------------------------------

/// What is open: nothing, the menu, or one of the dialogs a choice leads to.
#[derive(Debug, Default)]
pub enum Mode {
    #[default]
    Closed,
    Menu(Menu),
    /// Add to Playlist: which playlist.
    Picker(Picker),
    /// New Playlist: its name.
    Naming(Naming),
    /// Delete from Library, asked first.
    Confirm(Target),
    Credits(Credits),
}

#[derive(Debug)]
pub struct Menu {
    pub target: Target,
    pub choices: Vec<Choice>,
    pub selected: usize,
}

/// The playlists a target can be added to. Row 0 is New Playlist, then [`Picker::playlists`].
#[derive(Debug)]
pub struct Picker {
    pub target: Target,
    /// The editable library playlists (never the target itself).
    pub playlists: Vec<Playlist>,
    pub selected: usize,
}

impl Picker {
    pub fn rows(&self) -> usize {
        1 + self.playlists.len()
    }
}

#[derive(Debug)]
pub struct Naming {
    pub target: Target,
    pub text: String,
}

#[derive(Debug)]
pub struct Credits {
    /// The song's catalogue id (what the answer is matched on).
    pub key: String,
    pub title: String,
    pub subtitle: String,
    pub state: CreditsState,
    /// The first line shown.
    pub scroll: usize,
}

#[derive(Debug, PartialEq)]
pub enum CreditsState {
    Loading,
    Lines(Vec<CreditLine>),
    /// Why they could not be loaded.
    Failed(String),
}

/// One line of the credits overlay: a role (a heading) or a name under it; empty between roles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreditLine {
    pub heading: bool,
    pub text: String,
}

/// The overlay's lines: each role, the people credited with it under it, a blank line between
/// roles.
pub fn credit_lines(credits: &[Credit]) -> Vec<CreditLine> {
    let mut lines = Vec::new();
    for (i, c) in credits.iter().enumerate() {
        if i > 0 {
            lines.push(CreditLine { heading: false, text: String::new() });
        }
        lines.push(CreditLine { heading: true, text: c.role.clone() });
        lines.extend(c.names.iter().map(|n| CreditLine { heading: false, text: n.clone() }));
    }
    lines
}

/// The actions state the app holds.
#[derive(Default)]
pub struct Actions {
    pub mode: Mode,
    /// Hands a request to the worker (a channel send); None when there is none (the demo,
    /// headless, most tests).
    ask: Option<Box<dyn FnMut(Request)>>,
    /// The worker's answers that carry data.
    outcomes: Option<Receiver<Outcome>>,
    /// Syncs the library again in the background.
    sync: Option<Box<dyn FnMut()>>,
    /// Ratings known this session, by [`rating_key`]. Shared (never copied) with the frame being
    /// drawn, which reads hearts from it.
    ratings: Arc<HashMap<String, Rating>>,
    /// Asked for and not answered yet: never asked twice.
    asked: HashSet<String>,
    /// A ratings read failed: the songs on screen wait until then.
    quiet_until: Option<Instant>,
    /// `m`: the engine plays at volume 0 and the app's volume waits to come back.
    pub muted: bool,
}

/// Moves a selection among `len` rows for an arrow, paging, Home or End key (vi keys too); false
/// for any other key.
fn step(selected: &mut usize, code: KeyCode, len: usize, page: usize) -> bool {
    let last = len.saturating_sub(1);
    let page = page.max(1);
    *selected = match code {
        KeyCode::Up | KeyCode::Char('k') => selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => (*selected + 1).min(last),
        KeyCode::PageUp => selected.saturating_sub(page),
        KeyCode::PageDown => (*selected + page).min(last),
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => last,
        _ => return false,
    };
    true
}

fn quoted(item: &Item) -> String {
    format!("\"{}\"", item_name(item))
}

impl<C: Catalog, E: EngineLink> App<C, E> {
    // ---- wiring ----

    /// Where actions that need Apple Music go: the worker ([`start`]) runs them off this thread
    /// and answers through the inbox; `outcomes` is the worker's channel for answers that carry
    /// data. Without it only what needs no network works (queueing library songs, an artist's
    /// page).
    pub fn set_actions(&mut self, ask: impl FnMut(Request) + 'static, outcomes: Receiver<Outcome>) {
        self.actions.ask = Some(Box::new(ask));
        self.actions.outcomes = Some(outcomes);
    }

    /// What syncs the library again in the background after an action changed it.
    pub fn set_library_sync(&mut self, sync: impl FnMut() + 'static) {
        self.actions.sync = Some(Box::new(sync));
    }

    // ---- what the screen reads ----

    /// The open menu or dialog, if any.
    pub fn actions_mode(&self) -> &Mode {
        &self.actions.mode
    }

    /// Whether `m` muted the sound.
    pub fn muted(&self) -> bool {
        self.actions.muted
    }

    /// A song's rating as far as this session knows (None when not known).
    pub fn song_rating(&self, song: &Song) -> Rating {
        song_key(song).and_then(|k| self.actions.ratings.get(k).copied()).unwrap_or_default()
    }

    /// The ratings known, shared with the frame being drawn (no copy).
    pub fn ratings(&self) -> Arc<HashMap<String, Rating>> {
        self.actions.ratings.clone()
    }

    // ---- mute ----

    /// `m`: mutes (the engine plays at volume 0) or unmutes (the volume comes back).
    pub(crate) fn toggle_mute(&mut self) {
        if self.actions.muted {
            self.unmute();
            self.status = Some(format!("Sound on: volume {}%", self.volume));
        } else if self.send(Command::SetVolume { volume: 0.0 }) {
            self.actions.muted = true;
            self.status = Some("Muted: m turns the sound back on".into());
        }
        self.dirty = true;
    }

    /// Brings the volume back if muted (also before any volume change, which unmutes as on the
    /// web). Nothing happens when not muted.
    pub(crate) fn unmute(&mut self) {
        if !self.actions.muted {
            return;
        }
        self.actions.muted = false;
        self.send(Command::SetVolume { volume: self.volume as f64 / 100.0 });
        self.dirty = true;
    }

    // ---- opening the menu ----

    /// The item under the cursor, in whatever list the view shows; None on a section header or
    /// in an empty list.
    fn selected_item(&self) -> Option<Item> {
        // The sidebar has the focus: a library playlist there, else nothing.
        if self.sidebar.focused && self.sidebar_shown() {
            let i = self.sidebar.cursor.selected.checked_sub(self.sidebar.playlist_row(0))?;
            return self.sidebar.playlists.get(i).cloned().map(Item::Playlist);
        }
        // A page on screen (a section's, or one opened over a view): its track, or the item
        // selected on a shelf or in a list.
        if let Some(p) = self.shown_page() {
            return p.song().cloned().map(Item::Song).or_else(|| p.item().cloned());
        }
        #[allow(unreachable_patterns)]
        match self.view {
            View::Search => match &self.search.album {
                Some(a) => a.open.song(a.open.cursor.selected).cloned().map(Item::Song),
                // Whatever the row holds: a song, album, artist, playlist, station, show or
                // category (see crate::app::search).
                None => self.search.item_at(self.search.cursor.selected),
            },
            View::Songs => self.songs.row(self.songs.cursor.selected).cloned().map(Item::Song),
            View::Albums => match &self.albums.open {
                Some(o) => o.song(o.cursor.selected).cloned().map(Item::Song),
                None => self.albums.items.get(self.albums.cursor.selected).cloned().map(Item::Album),
            },
            View::Playlists => match &self.playlists.open {
                Some(o) => o.song(o.cursor.selected).cloned().map(Item::Song),
                None => self.playlists.items.get(self.playlists.cursor.selected).cloned().map(Item::Playlist),
            },
            View::Queue => self.queue.get(self.queue_cursor.selected).cloned().map(Item::Song),
            _ => None,
        }
    }

    /// What `.` opens the menu for: the item under the cursor, else the playing song. A radio
    /// entry of the queue (a live station, an episode) is shown as the station or episode it is,
    /// never as a song.
    pub(crate) fn action_target(&self) -> Option<Target> {
        if let Some(item) = self.selected_item() {
            return Some(Target { item: self.as_radio(item), now_playing: false });
        }
        self.queue.current().map(|s| Target { item: self.as_radio(Item::Song(s.clone())), now_playing: true })
    }

    /// A radio queue entry as its station or episode; anything else as it is.
    fn as_radio(&self, item: Item) -> Item {
        match item {
            Item::Song(s) if radio_song(&s) => radio_item(&s, self.is_live(&s)),
            other => other,
        }
    }

    /// The rating cached for an item (None when not known).
    fn item_rating(&self, item: &Item) -> Rating {
        rating_key(item).and_then(|k| self.actions.ratings.get(&k).copied()).unwrap_or_default()
    }

    /// `.`: the menu for the item under the cursor (or the playing song). An item whose rating
    /// is not known yet is asked about; the menu says Favourite until the answer comes.
    pub(crate) fn open_actions(&mut self) {
        self.dirty = true;
        let Some(target) = self.action_target() else {
            self.status = Some("Nothing selected and nothing playing".into());
            return;
        };
        let choices = with_pin(choices(&target.item, self.item_rating(&target.item)), &target.item, self.pinned(&target.item));
        if choices.is_empty() {
            self.status = Some(format!("Nothing to do with {}", quoted(&target.item)));
            return;
        }
        self.ask_rating(&target.item);
        self.actions.mode = Mode::Menu(Menu { target, choices, selected: 0 });
    }

    /// Whether a menu or dialog is open (it takes every key then).
    pub fn actions_open(&self) -> bool {
        !matches!(self.actions.mode, Mode::Closed)
    }

    /// A key while a menu or dialog is open: it acts there and nowhere else. False when none is
    /// open (the key is the app's).
    pub(crate) fn actions_key(&mut self, code: KeyCode, ctrl: bool, alt: bool) -> bool {
        if !self.actions_open() {
            return false;
        }
        self.dirty = true;
        let rows = self.rows;
        let mode = std::mem::take(&mut self.actions.mode);
        self.actions.mode = match mode {
            Mode::Closed => Mode::Closed,
            Mode::Menu(mut m) => match code {
                KeyCode::Enter => {
                    let choice = m.choices[m.selected.min(m.choices.len() - 1)];
                    self.choose(m.target, choice);
                    return true;
                }
                KeyCode::Esc | KeyCode::Char('.') | KeyCode::Backspace => Mode::Closed,
                code => {
                    step(&mut m.selected, code, m.choices.len(), rows);
                    Mode::Menu(m)
                }
            },
            Mode::Picker(mut p) => match code {
                KeyCode::Enter if p.selected == 0 => Mode::Naming(Naming { target: p.target, text: String::new() }),
                KeyCode::Enter => {
                    let playlist = p.playlists.swap_remove(p.selected - 1);
                    self.add_to_playlist(p.target, playlist);
                    return true;
                }
                KeyCode::Esc | KeyCode::Backspace => Mode::Closed,
                code => {
                    let len = p.rows();
                    step(&mut p.selected, code, len, rows);
                    Mode::Picker(p)
                }
            },
            Mode::Naming(mut n) => {
                match code {
                    KeyCode::Esc => return true,
                    KeyCode::Enter => {
                        let name = n.text.trim().to_string();
                        if !name.is_empty() {
                            self.create_playlist(n.target, name);
                            return true;
                        }
                    }
                    KeyCode::Backspace => {
                        n.text.pop();
                    }
                    KeyCode::Char('u' | 'U') if ctrl && !alt => n.text.clear(),
                    // Plain characters, and AltGr ones (reported as Ctrl+Alt on Windows).
                    KeyCode::Char(c) if ctrl == alt => push_limited(&mut n.text, c),
                    KeyCode::Tab => push_limited(&mut n.text, ' '),
                    _ => {}
                }
                Mode::Naming(n)
            }
            // Only `y` deletes: Enter chose Delete from Library in the menu, so a held Enter
            // (auto-repeat) must never answer this too.
            Mode::Confirm(target) => match code {
                KeyCode::Char('y' | 'Y') if !ctrl && !alt => {
                    let working = format!("Deleting {} from your library...", quoted(&target.item));
                    self.ask_worker(Request::DeleteFromLibrary(target.item), working);
                    return true;
                }
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('n' | 'N') => Mode::Closed,
                _ => Mode::Confirm(target),
            },
            Mode::Credits(mut c) => match code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Backspace => Mode::Closed,
                code => {
                    let len = match &c.state {
                        CreditsState::Lines(lines) => lines.len(),
                        _ => 0,
                    };
                    // The last screenful ends with the last line.
                    let max = len.saturating_sub(rows.max(1));
                    step(&mut c.scroll, code, max + 1, rows);
                    Mode::Credits(c)
                }
            },
        };
        true
    }

    /// Pasted text while a dialog is open: into the name input, ignored elsewhere. False when
    /// none is open.
    pub(crate) fn actions_paste(&mut self, text: &str) -> bool {
        match &mut self.actions.mode {
            Mode::Closed => false,
            Mode::Naming(n) => {
                for c in text.chars() {
                    push_limited(&mut n.text, if c.is_control() { ' ' } else { c });
                }
                self.dirty = true;
                true
            }
            _ => true,
        }
    }

    // ---- acting on a choice ----

    /// Hands a request to the worker and says what is going on (unless `working` is empty);
    /// false (with a word on the status line) when there is no worker.
    fn ask_worker(&mut self, request: Request, working: String) -> bool {
        self.dirty = true;
        let Some(ask) = self.actions.ask.as_mut() else {
            self.status = Some("Not available: Prestissimo is not connected to Apple Music here".into());
            return false;
        };
        ask(request);
        if !working.is_empty() {
            self.status = Some(working);
        }
        true
    }

    fn choose(&mut self, target: Target, choice: Choice) {
        self.dirty = true;
        let name = quoted(&target.item);
        match choice {
            Choice::PlayNext | Choice::PlayLast => self.queue_target(target, choice == Choice::PlayNext),
            Choice::Favourite => {
                self.ask_worker(Request::Rate { item: target.item, rating: Rating::Love }, format!("Adding {name} to Favourites..."));
            }
            Choice::Unfavourite => {
                self.ask_worker(Request::Rate { item: target.item, rating: Rating::None }, format!("Removing {name} from Favourites..."));
            }
            Choice::SuggestLess => {
                self.ask_worker(Request::Rate { item: target.item, rating: Rating::Dislike }, format!("Suggesting less like {name}..."));
            }
            Choice::AddToLibrary => {
                self.ask_worker(Request::AddToLibrary(target.item), format!("Adding {name} to your library..."));
            }
            Choice::DeleteFromLibrary => self.actions.mode = Mode::Confirm(target),
            Choice::AddToPlaylist => self.open_picker(target),
            Choice::GoToArtist => match &target.item {
                // An artist's own page needs no lookup; one known by name only shows what the
                // library holds of them.
                Item::Artist(a) => {
                    if let Some(id) = nonempty(a.catalog_id.as_deref()) {
                        let key = format!("artist:{id}");
                        self.open_page(&key);
                    } else {
                        let a = a.clone();
                        self.open_library_artist(a);
                    }
                }
                _ => {
                    self.ask_worker(Request::GoToArtist(target.item), "Finding the artist...".into());
                }
            },
            Choice::GoToAlbum => {
                if let Item::Song(s) = target.item {
                    self.ask_worker(Request::GoToAlbum(s), "Finding the album...".into());
                }
            }
            Choice::CreateStation => {
                self.ask_worker(Request::CreateStation(target.item), format!("Finding a station for {name}..."));
            }
            Choice::ViewCredits => {
                let Item::Song(s) = target.item else { return };
                let Some(key) = s.catalog_id.clone() else { return };
                let (title, subtitle) = (s.name.clone(), s.artist.clone());
                if self.ask_worker(Request::Credits(s), String::new()) {
                    self.actions.mode = Mode::Credits(Credits { key, title, subtitle, state: CreditsState::Loading, scroll: 0 });
                }
            }
            Choice::CopyLink => {
                self.ask_worker(Request::CopyLink(target.item), "Copying the link...".into());
            }
            Choice::Pin => {
                self.ask_worker(Request::Pin(target.item), format!("Pinning {name}..."));
            }
            Choice::Unpin => {
                self.ask_worker(Request::Unpin(target.item), format!("Unpinning {name}..."));
            }
            Choice::Open => self.open_item(target.item),
        }
    }

    /// Whether a library item is among the pins (the Pins shelf of the library's Recently Added
    /// page, when it has been read this session).
    fn pinned(&self, item: &Item) -> bool {
        let Some(id) = prestissimo_apple::pins::pin_id(item) else { return false };
        let shelf = self
            .pages
            .roots
            .iter()
            .filter(|p| p.key == super::pages::RECENTLY_ADDED)
            .flat_map(|p| &p.page.shelves)
            .find(|s| s.title == crate::browse_worker::PINS);
        shelf.is_some_and(|s| s.items.iter().any(|i| prestissimo_apple::pins::pin_id(i) == Some(id)))
    }

    /// `F` on an artist's page (SEARCH track): Favourite, or Remove from Favourites when the
    /// artist is known to be one; the rating is asked about too, for the menu.
    pub(crate) fn toggle_favourite(&mut self, item: Item) {
        let choice = if self.item_rating(&item) == Rating::Love { Choice::Unfavourite } else { Choice::Favourite };
        self.ask_rating(&item);
        self.choose(Target { item, now_playing: false }, choice);
    }

    /// The songs of an item when the library has them at hand (a song itself, a library album's
    /// or playlist's songs); None when they must be fetched from Apple Music.
    fn local_songs(&self, item: &Item) -> Option<Vec<Song>> {
        match item {
            Item::Song(s) => Some(vec![s.clone()]),
            Item::Show(e) if e.episode => Some(vec![super::pages::episode_song(e)]),
            Item::Album(a) if a.library_id.is_some() => self.catalog.album_songs(a).ok().filter(|v| !v.is_empty()),
            Item::Playlist(p) if p.library_id.is_some() => self.catalog.playlist_songs(p).ok().filter(|v| !v.is_empty()),
            _ => None,
        }
    }

    /// Play Next and Play Last: the songs at hand go into the queue now; an Apple Music album's
    /// or playlist's are fetched first (by the worker).
    fn queue_target(&mut self, target: Target, next: bool) {
        match self.local_songs(&target.item) {
            Some(songs) => {
                let songs: Vec<Arc<Song>> = songs.into_iter().filter(playable).map(Arc::new).collect();
                self.queue_songs(songs, next);
            }
            None => {
                let working = format!("Getting the songs of {}...", quoted(&target.item));
                self.ask_worker(Request::Enqueue { item: target.item, next }, working);
            }
        }
    }

    /// Puts songs next in the queue or at its end, as `A` and `a` do.
    fn queue_songs(&mut self, songs: Vec<Arc<Song>>, next: bool) {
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

    /// Add to Playlist: the editable library playlists (not the target itself), after New
    /// Playlist.
    fn open_picker(&mut self, target: Target) {
        let own = match &target.item {
            Item::Playlist(p) => p.library_id.clone(),
            _ => None,
        };
        let playlists = match self.catalog.playlists() {
            Ok(all) => all.into_iter().filter(|p| p.can_edit && p.library_id.is_some() && p.library_id != own).collect(),
            Err(e) => {
                self.status = Some(format!("Loading playlists failed: {e:#}"));
                Vec::new()
            }
        };
        self.actions.mode = Mode::Picker(Picker { target, playlists, selected: 0 });
    }

    fn add_to_playlist(&mut self, target: Target, playlist: Playlist) {
        let songs = self.local_songs(&target.item);
        let working = format!("Adding to \"{}\"...", playlist.name);
        self.ask_worker(Request::AddToPlaylist { playlist, item: target.item, songs }, working);
    }

    fn create_playlist(&mut self, target: Target, name: String) {
        let songs = self.local_songs(&target.item);
        let working = format!("Creating the playlist \"{name}\"...");
        self.ask_worker(Request::CreatePlaylist { name, item: target.item, songs }, working);
    }

    // ---- answers ----

    /// An action finished ([`Update::ActionDone`]): the data the worker sent ahead of it is
    /// taken in, the message goes to the status line (unless empty, or a fatal engine error holds
    /// the line), and a changed library is synced again in the background.
    pub(crate) fn finish_action(&mut self, message: String, library_changed: bool) {
        while let Some(o) = self.actions.outcomes.as_ref().and_then(|r| r.try_recv().ok()) {
            self.take_outcome(o);
        }
        if !message.is_empty() {
            self.background_status(message);
        }
        if library_changed {
            if let Some(sync) = self.actions.sync.as_mut() {
                sync();
            }
            // The library's pages (Recently Added, Artists, Made for You) come from Apple Music,
            // which has the change already: fetched afresh, not from the worker's memory.
            self.library_pages_changed();
        }
        self.dirty = true;
    }

    fn take_outcome(&mut self, outcome: Outcome) {
        self.dirty = true;
        match outcome {
            Outcome::Credits { key, credits } => {
                if let Mode::Credits(c) = &mut self.actions.mode {
                    if c.key == key {
                        c.state = match credits {
                            Ok(credits) => CreditsState::Lines(credit_lines(&credits)),
                            Err(why) => CreditsState::Failed(why),
                        };
                        c.scroll = 0;
                    }
                }
            }
            Outcome::Open(key) => self.open_page(&key),
            // It says what it does ("Starting <name>...", or why it cannot).
            Outcome::Station(station) => self.play_station(station),
            Outcome::Enqueue { songs, next } => {
                let songs: Vec<Arc<Song>> = songs.into_iter().filter(playable).map(Arc::new).collect();
                self.queue_songs(songs, next);
            }
            Outcome::Rated { key, rating } => self.remember_rating(key, rating),
            // The pins changed: the library's pages are read afresh (no library sync needed).
            Outcome::PinsChanged => self.library_pages_changed(),
            Outcome::RatingsFailed(keys) => {
                for k in &keys {
                    self.actions.asked.remove(k);
                }
                self.actions.quiet_until = Some(Instant::now() + RATINGS_RETRY);
            }
        }
    }

    /// A song's rating arrived ([`Update::SongRating`]).
    pub(crate) fn rating_arrived(&mut self, song_id: String, rating: Rating) {
        self.remember_rating(song_id, rating);
    }

    /// Caches a rating; an open menu for that item offers Favourite or Remove from Favourites
    /// accordingly (the selection stays on the same entry).
    fn remember_rating(&mut self, key: String, rating: Rating) {
        self.actions.asked.remove(&key);
        let pinned = match &self.actions.mode {
            Mode::Menu(m) => self.pinned(&m.target.item),
            _ => false,
        };
        if let Mode::Menu(m) = &mut self.actions.mode {
            if rating_key(&m.target.item).as_deref() == Some(key.as_str()) {
                let same = |c: Choice| if c == Choice::Unfavourite { Choice::Favourite } else { c };
                let was = m.choices.get(m.selected).copied().map(same);
                m.choices = with_pin(choices(&m.target.item, rating), &m.target.item, pinned);
                m.selected = was
                    .and_then(|w| m.choices.iter().position(|&c| same(c) == w))
                    .unwrap_or(m.selected)
                    .min(m.choices.len().saturating_sub(1));
            }
        }
        Arc::make_mut(&mut self.actions.ratings).insert(key, rating);
        self.dirty = true;
    }

    /// Asks the worker for one item's rating unless it is known or already asked.
    fn ask_rating(&mut self, item: &Item) {
        let (Some(kind), Some(key)) = (rated_kind(item), rating_key(item)) else { return };
        if self.actions.ratings.contains_key(&key) || self.actions.asked.contains(&key) {
            return;
        }
        if let Some(ask) = self.actions.ask.as_mut() {
            ask(Request::Ratings { kind, ids: vec![key.clone()] });
            self.actions.asked.insert(key);
        }
    }

    /// Calls `f` with every song the screen shows (or is about to: a row more than fits), the
    /// playing song first. Only the visible rows of any list are touched.
    fn for_visible_songs(&self, f: &mut dyn FnMut(&Song)) {
        if let Some(s) = self.queue.current() {
            f(s);
        }
        let window = |c: Cursor, n: usize| c.top..c.top.saturating_add(n);
        let (rows, open_rows) = (self.rows + 1, self.open_rows() + 1);
        // A page: the visible part of its track list. Shelf cards draw no heart, so their songs
        // are not asked about (a 30 x 50 page would be 1,500 ids); the menu asks about the one
        // it opens for.
        if let Some(p) = self.shown_page() {
            window(p.tracks_cursor, rows).filter_map(|i| p.tracks.get(i)).for_each(|s| f(&**s));
            return;
        }
        #[allow(unreachable_patterns)]
        match self.view {
            View::Search => match &self.search.album {
                Some(a) => window(a.open.cursor, open_rows).filter_map(|i| a.open.song(i)).for_each(|s| f(s)),
                None => window(self.search.cursor, rows).filter_map(|i| self.search.song_at(i)).for_each(|s| f(s)),
            },
            View::Songs => window(self.songs.cursor, rows).filter_map(|i| self.songs.row(i)).for_each(|s| f(s)),
            View::Albums => {
                if let Some(o) = &self.albums.open {
                    window(o.cursor, open_rows).filter_map(|i| o.song(i)).for_each(|s| f(s));
                }
            }
            View::Playlists => {
                if let Some(o) = &self.playlists.open {
                    window(o.cursor, open_rows).filter_map(|i| o.song(i)).for_each(|s| f(s));
                }
            }
            View::Queue => window(self.queue_cursor, rows).filter_map(|i| self.queue.get(i)).for_each(|s| f(s)),
            _ => {}
        }
    }

    /// Asks the worker about the songs on screen whose ratings are not known (once each, in
    /// batches), so their hearts show. Cheap when there is nothing to ask; nothing without a
    /// worker, and nothing for a while after a read failed.
    pub(crate) fn request_visible_ratings(&mut self) {
        if self.actions.ask.is_none() || self.actions.quiet_until.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let mut wanted: Vec<String> = Vec::new();
        {
            let (known, asked) = (&self.actions.ratings, &self.actions.asked);
            // A screenful: a scan of the few ids gathered is cheaper than hashing them again.
            self.for_visible_songs(&mut |s| {
                if let Some(k) = song_key(s) {
                    if !known.contains_key(k) && !asked.contains(k) && !wanted.iter().any(|w| w == k) {
                        wanted.push(k.to_string());
                    }
                }
            });
        }
        if wanted.is_empty() {
            return;
        }
        self.actions.asked.extend(wanted.iter().cloned());
        if let Some(ask) = self.actions.ask.as_mut() {
            for ids in wanted.chunks(RATINGS_BATCH) {
                ask(Request::Ratings { kind: Rated::Song, ids: ids.to_vec() });
            }
        }
    }
}

fn push_limited(text: &mut String, c: char) {
    if text.chars().count() < NAME_LIMIT {
        text.push(c);
    }
}

// ---------------------------------------------------------------------------------------------
// The worker
// ---------------------------------------------------------------------------------------------

/// What the app asks the worker to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// Reads ratings (by [`rating_key`]); answered for every id, None for the unrated.
    Ratings { kind: Rated, ids: Vec<String> },
    /// Favourite (Love), Suggest Less (Dislike) or neither (None).
    Rate { item: Item, rating: Rating },
    AddToLibrary(Item),
    DeleteFromLibrary(Item),
    /// Adds `songs` (None: the tracks of `item`, fetched) to a library playlist.
    AddToPlaylist { playlist: Playlist, item: Item, songs: Option<Vec<Song>> },
    /// Creates a library playlist with `songs` (None: the tracks of `item`, fetched).
    CreatePlaylist { name: String, item: Item, songs: Option<Vec<Song>> },
    /// Fetches the tracks of an Apple Music album or playlist and queues them (Play Next when
    /// `next`, else Play Last).
    Enqueue { item: Item, next: bool },
    Credits(Song),
    GoToArtist(Item),
    GoToAlbum(Song),
    CreateStation(Item),
    CopyLink(Item),
    /// Pins or unpins a library item.
    Pin(Item),
    Unpin(Item),
}

/// An answer that carries data, taken in by the app when the `ActionDone` after it arrives.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// A song's credits (by its catalogue id), or why they could not be loaded.
    Credits { key: String, credits: Result<Vec<Credit>, String> },
    /// A page to open ("artist:<id>", "album:<id>").
    Open(String),
    /// A station to play.
    Station(Station),
    /// Songs to queue.
    Enqueue { songs: Vec<Song>, next: bool },
    /// An album's or playlist's rating (songs come as [`Update::SongRating`]).
    Rated { key: String, rating: Rating },
    /// Reading these ratings failed (they may be asked again later).
    RatingsFailed(Vec<String>),
    /// A pin was added or removed.
    PinsChanged,
}

/// What the worker answers one request with, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// [`Update::ActionDone`].
    Done { message: String, library_changed: bool },
    /// [`Update::SongRating`].
    Rating { song_id: String, rating: Rating },
    Outcome(Outcome),
}

/// Apple Music as the worker uses it; failures are short messages for the status line. The real
/// one is [`AppleDoer`]; tests use a recording fake.
pub trait Doer: Send + 'static {
    /// The ratings found among `ids` (those not answered have none).
    fn ratings(&mut self, kind: Rated, ids: &[String]) -> Result<Vec<(String, Rating)>, String>;
    fn rate(&mut self, item: &Item, rating: Rating) -> Result<(), String>;
    fn add_to_library(&mut self, item: &Item) -> Result<(), String>;
    fn delete_from_library(&mut self, item: &Item) -> Result<(), String>;
    fn add_to_playlist(&mut self, playlist_id: &str, songs: &[Song]) -> Result<(), String>;
    fn create_playlist(&mut self, name: &str, songs: &[Song]) -> Result<Playlist, String>;
    /// The tracks of an album or playlist.
    fn tracks(&mut self, item: &Item) -> Result<Vec<Song>, String>;
    fn credits(&mut self, song_id: &str) -> Result<Vec<Credit>, String>;
    /// The catalogue ids of a song's artist and album.
    fn song_links(&mut self, song_id: &str) -> Result<(Option<String>, Option<String>), String>;
    fn station_for(&mut self, item: &Item) -> Result<Option<Station>, String>;
    /// The account's storefront ("us").
    fn storefront(&mut self) -> Result<String, String>;
    fn copy_to_clipboard(&mut self, text: &str) -> Result<(), String>;
    /// Pins (`pin`) or unpins a library item. Only the real Apple Music does; fakes refuse.
    fn pin(&mut self, item: &Item, pin: bool) -> Result<(), String> {
        let _ = (item, pin);
        Err("pins are not available here".into())
    }
}

fn done(message: impl Into<String>, library_changed: bool) -> Reply {
    Reply::Done { message: message.into(), library_changed }
}

/// A rating as the app hears it: songs as `SongRating`, albums and playlists as an outcome.
fn rated(kind: Rated, key: String, rating: Rating) -> Reply {
    match kind {
        Rated::Song => Reply::Rating { song_id: key, rating },
        Rated::Album | Rated::Playlist | Rated::Artist => Reply::Outcome(Outcome::Rated { key, rating }),
    }
}

/// "\"Song\"" for one song, "12 songs" for more.
fn songs_word(songs: &[Song]) -> String {
    match songs {
        [one] => format!("\"{}\"", one.name),
        many => format!("{} songs", many.len()),
    }
}

/// The songs a playlist request adds: those given, or the item's tracks.
fn resolve_songs<D: Doer + ?Sized>(doer: &mut D, item: &Item, songs: Option<Vec<Song>>) -> Result<Vec<Song>, String> {
    match songs {
        Some(s) => Ok(s),
        None => doer.tracks(item),
    }
}

/// The radio entry (a live station or an episode kept as a song) a request would write or look up
/// as a song, if it names one: such a request is refused, never sent to Apple Music.
fn radio_in(request: &Request) -> Option<&Song> {
    let item = match request {
        Request::Rate { item, .. }
        | Request::AddToLibrary(item)
        | Request::DeleteFromLibrary(item)
        | Request::AddToPlaylist { item, .. }
        | Request::CreatePlaylist { item, .. }
        | Request::GoToArtist(item)
        | Request::CreateStation(item)
        | Request::CopyLink(item)
        | Request::Pin(item)
        | Request::Unpin(item) => item,
        Request::Credits(song) | Request::GoToAlbum(song) => return Some(song).filter(|s| radio_song(s)),
        Request::Ratings { .. } | Request::Enqueue { .. } => return None,
    };
    match item {
        Item::Song(s) if radio_song(s) => Some(s),
        _ => None,
    }
}

/// Carries out one request with `doer`: the replies, in the order the app gets them.
pub fn answer<D: Doer + ?Sized>(doer: &mut D, request: Request) -> Vec<Reply> {
    if let Some(song) = radio_in(&request) {
        return vec![done(format!("\"{}\" is radio, not a song: that is not available for it", song.name), false)];
    }
    let request = match request {
        // Radio among the songs given for a playlist never goes to Apple Music.
        Request::AddToPlaylist { playlist, item, songs } => {
            Request::AddToPlaylist { playlist, item, songs: songs.map(|v| v.into_iter().filter(|s| !radio_song(s)).collect()) }
        }
        Request::CreatePlaylist { name, item, songs } => {
            Request::CreatePlaylist { name, item, songs: songs.map(|v| v.into_iter().filter(|s| !radio_song(s)).collect()) }
        }
        other => other,
    };
    match request {
        Request::Ratings { kind, ids } => match doer.ratings(kind, &ids) {
            Ok(found) => {
                let found: HashMap<String, Rating> = found.into_iter().collect();
                ids.into_iter()
                    .map(|id| {
                        let rating = found.get(&id).copied().unwrap_or_default();
                        rated(kind, id, rating)
                    })
                    .collect()
            }
            Err(_) => vec![Reply::Outcome(Outcome::RatingsFailed(ids))],
        },
        Request::Rate { item, rating } => {
            let name = quoted(&item);
            match doer.rate(&item, rating) {
                Ok(()) => {
                    let mut replies = Vec::new();
                    if let (Some(kind), Some(key)) = (rated_kind(&item), rating_key(&item)) {
                        replies.push(rated(kind, key, rating));
                    }
                    replies.push(done(
                        match rating {
                            Rating::Love => format!("Added {name} to Favourites"),
                            Rating::None => format!("Removed {name} from Favourites"),
                            Rating::Dislike => format!("Apple Music will suggest less like {name}"),
                        },
                        false,
                    ));
                    replies
                }
                Err(why) => vec![done(
                    match rating {
                        Rating::Love => format!("Could not add {name} to Favourites: {why}"),
                        Rating::None => format!("Could not remove {name} from Favourites: {why}"),
                        Rating::Dislike => format!("Could not suggest less like {name}: {why}"),
                    },
                    false,
                )],
            }
        }
        Request::AddToLibrary(item) => match doer.add_to_library(&item) {
            Ok(()) => vec![done(format!("Added {} to your library", quoted(&item)), true)],
            Err(why) => vec![done(format!("Could not add {} to your library: {why}", quoted(&item)), false)],
        },
        Request::DeleteFromLibrary(item) => match doer.delete_from_library(&item) {
            Ok(()) => vec![done(format!("Deleted {} from your library", quoted(&item)), true)],
            Err(why) => vec![done(format!("Could not delete {} from your library: {why}", quoted(&item)), false)],
        },
        Request::AddToPlaylist { playlist, item, songs } => {
            let Some(id) = nonempty(playlist.library_id.as_deref()) else {
                return vec![done(format!("\"{}\" is not a playlist in your library", playlist.name), false)];
            };
            let songs = match resolve_songs(doer, &item, songs) {
                Ok(s) => s,
                Err(why) => return vec![done(format!("Could not get the songs of {}: {why}", quoted(&item)), false)],
            };
            if songs.is_empty() {
                return vec![done(format!("No songs to add from {}", quoted(&item)), false)];
            }
            match doer.add_to_playlist(id, &songs) {
                Ok(()) => vec![done(format!("Added {} to \"{}\"", songs_word(&songs), playlist.name), true)],
                Err(why) => vec![done(format!("Could not add to \"{}\": {why}", playlist.name), false)],
            }
        }
        Request::CreatePlaylist { name, item, songs } => {
            let songs = match resolve_songs(doer, &item, songs) {
                Ok(s) => s,
                Err(why) => return vec![done(format!("Could not get the songs of {}: {why}", quoted(&item)), false)],
            };
            match doer.create_playlist(&name, &songs) {
                Ok(_) if songs.is_empty() => vec![done(format!("Created the playlist \"{name}\""), true)],
                Ok(_) => vec![done(format!("Created the playlist \"{name}\" with {}", songs_word(&songs)), true)],
                Err(why) => vec![done(format!("Could not create the playlist \"{name}\": {why}"), false)],
            }
        }
        Request::Enqueue { item, next } => match doer.tracks(&item) {
            Ok(songs) => vec![Reply::Outcome(Outcome::Enqueue { songs, next }), done("", false)],
            Err(why) => vec![done(format!("Could not get the songs of {}: {why}", quoted(&item)), false)],
        },
        Request::Credits(song) => {
            let Some(id) = nonempty(song.catalog_id.as_deref()).map(str::to_string) else {
                return vec![done(format!("No credits for \"{}\"", song.name), false)];
            };
            let credits = doer.credits(&id);
            vec![Reply::Outcome(Outcome::Credits { key: id, credits }), done("", false)]
        }
        Request::GoToArtist(item) => {
            let found = match &item {
                Item::Artist(a) => Ok(nonempty(a.catalog_id.as_deref()).map(str::to_string)),
                Item::Song(s) => match nonempty(s.catalog_id.as_deref()) {
                    Some(id) => doer.song_links(id).map(|(artist, _)| artist),
                    None => Ok(None),
                },
                // An album's artist is its first track's.
                Item::Album(_) => doer.tracks(&item).and_then(|songs| match songs.iter().find_map(|s| nonempty(s.catalog_id.as_deref())) {
                    Some(id) => doer.song_links(id).map(|(artist, _)| artist),
                    None => Ok(None),
                }),
                Item::Playlist(_) | Item::Station(_) | Item::Category(_) | Item::Show(_) => Ok(None),
            };
            match found {
                Ok(Some(id)) => vec![Reply::Outcome(Outcome::Open(format!("artist:{id}"))), done("", false)],
                Ok(None) => vec![done(format!("Apple Music has no artist page for {}", quoted(&item)), false)],
                Err(why) => vec![done(format!("Could not find the artist: {why}"), false)],
            }
        }
        Request::GoToAlbum(song) => {
            let found = match nonempty(song.catalog_id.as_deref()) {
                Some(id) => doer.song_links(id).map(|(_, album)| album),
                None => Ok(None),
            };
            match found {
                Ok(Some(id)) => vec![Reply::Outcome(Outcome::Open(format!("album:{id}"))), done("", false)],
                Ok(None) => vec![done(format!("Apple Music has no album page for \"{}\"", song.name), false)],
                Err(why) => vec![done(format!("Could not find the album: {why}"), false)],
            }
        }
        Request::CreateStation(item) => match doer.station_for(&item) {
            Ok(Some(station)) => vec![Reply::Outcome(Outcome::Station(station)), done("", false)],
            Ok(None) => vec![done(format!("Apple Music has no station for {}", quoted(&item)), false)],
            Err(why) => vec![done(format!("Could not start a station for {}: {why}", quoted(&item)), false)],
        },
        Request::CopyLink(item) => {
            let storefront = match doer.storefront() {
                Ok(s) => s,
                Err(why) => return vec![done(format!("Could not copy the link: {why}"), false)],
            };
            match clipboard_text(&item, &storefront) {
                None => vec![done(format!("{} has no link to copy", quoted(&item)), false)],
                Some(url) => match doer.copy_to_clipboard(&url) {
                    Ok(()) => vec![done(format!("Link copied: {url}"), false)],
                    Err(why) => vec![done(format!("Could not copy the link: {why}"), false)],
                },
            }
        }
        Request::Pin(item) => pin_replies(doer, &item, true),
        Request::Unpin(item) => pin_replies(doer, &item, false),
    }
}

/// What Pin (`pin`) or Unpin answers: the pages to read afresh, then what happened.
fn pin_replies<D: Doer + ?Sized>(doer: &mut D, item: &Item, pin: bool) -> Vec<Reply> {
    let (verb, name) = (if pin { "pin" } else { "unpin" }, quoted(item));
    match doer.pin(item, pin) {
        Ok(()) => vec![Reply::Outcome(Outcome::PinsChanged), done(format!("{}ned {name}", if pin { "Pin" } else { "Unpin" }), false)],
        Err(why) => vec![done(format!("Could not {verb} {name}: {why}"), false)],
    }
}

/// Sends a request's replies to the app: outcomes into their channel, the rest through the
/// inbox. An outcome is always followed by an `ActionDone` (an empty one when the replies end
/// with it), which is what makes the app take it in.
fn deliver(replies: Vec<Reply>, notifier: &Notifier, outcomes: &Sender<Outcome>) {
    let mut untold = false;
    for reply in replies {
        match reply {
            Reply::Done { message, library_changed } => {
                notifier.send(Update::ActionDone { message, library_changed });
                untold = false;
            }
            Reply::Rating { song_id, rating } => notifier.send(Update::SongRating { song_id, rating }),
            Reply::Outcome(o) => {
                if outcomes.send(o).is_ok() {
                    untold = true;
                }
            }
        }
    }
    if untold {
        notifier.send(Update::ActionDone { message: String::new(), library_changed: false });
    }
}

/// Starts the actions worker: one thread, asleep on its channel until asked, with an Apple Music
/// client created the first time a request needs one. Send it [`Request`]s; its answers come
/// through `notifier` and the returned outcome channel. It ends when the sender is dropped.
pub fn start(notifier: Notifier) -> (Sender<Request>, Receiver<Outcome>) {
    start_with(AppleDoer::default(), notifier)
}

/// [`start`] with another doer (tests).
pub fn start_with<D: Doer>(mut doer: D, notifier: Notifier) -> (Sender<Request>, Receiver<Outcome>) {
    let (requests, inbox) = mpsc::channel::<Request>();
    let (outcomes, taken) = mpsc::channel::<Outcome>();
    std::thread::Builder::new()
        .name("actions".into())
        .spawn(move || {
            for request in inbox {
                // A doer that panics is an answer too, so the next request is still served.
                let replies = std::panic::catch_unwind(AssertUnwindSafe(|| answer(&mut doer, request)))
                    .unwrap_or_else(|_| vec![done("That did not work: Apple Music gave an answer Prestissimo could not read", false)]);
                deliver(replies, &notifier, &outcomes);
            }
        })
        .expect("spawning the actions worker");
    (requests, taken)
}

/// Apple Music for the worker: a [`prestissimo_apple::Client`] created on the first request
/// that needs one (and again after a failure to create it, say while offline). A client whose
/// sign-in Apple refused is dropped, so the next request reads the token again.
#[derive(Default)]
pub struct AppleDoer {
    /// Made again once the sign-in changed (see [`crate::signin::Kept`]): no write ever goes to
    /// an account the user signed out of.
    client: crate::signin::Kept<prestissimo_apple::Client>,
}

impl AppleDoer {
    fn with<T>(&mut self, f: impl FnOnce(&prestissimo_apple::Client) -> anyhow::Result<T>) -> Result<T, String> {
        let (client, stamp) = self.client.take_or(|| prestissimo_apple::Client::new().map_err(|e| reason(&e)))?;
        let result = f(&client);
        if !result.as_ref().err().is_some_and(refused_sign_in) {
            self.client.keep(client, stamp);
        }
        result.map_err(|e| reason(&e))
    }
}

/// Apple refused the sign-in (HTTP 401 or 403, as prestissimo-apple words its errors).
fn refused_sign_in(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("HTTP 401") || text.contains("HTTP 403")
}

/// A few words on why a request failed: as the search view says it when Apple Music answered
/// with a status, the network is down or there is no sign-in; otherwise the error's first words.
fn reason(e: &anyhow::Error) -> String {
    let short = crate::online::short_message(e);
    let text = format!("{e:#}");
    if text.to_lowercase().contains("http ") || short != "Apple Music did not answer" {
        return short;
    }
    let first: String = text.lines().next().unwrap_or("").chars().take(80).collect();
    if first.trim().is_empty() {
        short
    } else {
        first
    }
}

/// The ratings endpoint for `kind` and an id (library ids start "i.", "l." or "p.").
pub fn ratings_path(kind: Rated, id: &str) -> &'static str {
    match kind {
        Rated::Song if id.starts_with("i.") => "/v1/me/ratings/library-songs",
        Rated::Song => "/v1/me/ratings/songs",
        Rated::Album if id.starts_with("l.") => "/v1/me/ratings/library-albums",
        Rated::Album => "/v1/me/ratings/albums",
        Rated::Playlist if id.starts_with("p.") => "/v1/me/ratings/library-playlists",
        Rated::Playlist => "/v1/me/ratings/playlists",
        Rated::Artist => "/v1/me/ratings/artists",
    }
}

/// The ratings in a ratings response: `{"data": [{"id": "...", "attributes": {"value": 1}}]}`,
/// 1 a Favourite (love), -1 Suggest Less (dislike).
pub fn parse_ratings(body: &serde_json::Value) -> Vec<(String, Rating)> {
    let Some(data) = body["data"].as_array() else { return Vec::new() };
    data.iter()
        .filter_map(|r| {
            let id = r["id"].as_str()?;
            let rating = match r["attributes"]["value"].as_i64()? {
                1 => Rating::Love,
                -1 => Rating::Dislike,
                _ => Rating::None,
            };
            Some((id.to_string(), rating))
        })
        .collect()
}

/// Reads ratings in batches of [`RATINGS_BATCH`] ids per request, each batch from its endpoint;
/// `get(path, comma-separated ids)` does one GET. A 404 means none of a batch is rated.
pub fn read_ratings(
    get: &mut dyn FnMut(&str, &str) -> anyhow::Result<serde_json::Value>,
    kind: Rated,
    ids: &[String],
) -> anyhow::Result<Vec<(String, Rating)>> {
    let mut by_path: Vec<(&'static str, Vec<&str>)> = Vec::new();
    for id in ids {
        let path = ratings_path(kind, id);
        match by_path.iter_mut().find(|(p, _)| *p == path) {
            Some((_, group)) => group.push(id),
            None => by_path.push((path, vec![id])),
        }
    }
    let mut found = Vec::new();
    for (path, group) in by_path {
        for batch in group.chunks(RATINGS_BATCH) {
            match get(path, &batch.join(",")) {
                Ok(body) => found.extend(parse_ratings(&body)),
                Err(e) if format!("{e:#}").contains("HTTP 404") => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(found)
}

impl Doer for AppleDoer {
    fn ratings(&mut self, kind: Rated, ids: &[String]) -> Result<Vec<(String, Rating)>, String> {
        self.with(|c| read_ratings(&mut |path, ids| c.api_get(path, &[("ids", ids)]), kind, ids))
    }
    fn rate(&mut self, item: &Item, rating: Rating) -> Result<(), String> {
        self.with(|c| match item {
            // An artist is a Favourite or not, through the web app's favourites endpoint (SEARCH
            // track); there is no Suggest Less for one.
            Item::Artist(a) => match (nonempty(a.catalog_id.as_deref()), rating) {
                (_, Rating::Dislike) => anyhow::bail!("an artist cannot be suggested less"),
                (Some(id), rating) => c.favourite_artist(id, rating == Rating::Love),
                (None, _) => anyhow::bail!("this artist is not on Apple Music"),
            },
            _ => c.rate(item, rating),
        })
    }
    fn add_to_library(&mut self, item: &Item) -> Result<(), String> {
        self.with(|c| c.add_to_library(item))
    }
    fn delete_from_library(&mut self, item: &Item) -> Result<(), String> {
        self.with(|c| c.delete_from_library(item))
    }
    fn add_to_playlist(&mut self, playlist_id: &str, songs: &[Song]) -> Result<(), String> {
        self.with(|c| c.add_to_playlist(playlist_id, songs))
    }
    fn create_playlist(&mut self, name: &str, songs: &[Song]) -> Result<Playlist, String> {
        self.with(|c| c.create_playlist(name, "", songs))
    }
    fn tracks(&mut self, item: &Item) -> Result<Vec<Song>, String> {
        self.with(|c| match item {
            Item::Song(s) => Ok(vec![s.clone()]),
            Item::Album(a) => match nonempty(a.catalog_id.as_deref()) {
                Some(id) => c.album_tracks(id),
                None => anyhow::bail!("this album is not on Apple Music"),
            },
            Item::Playlist(p) => c.playlist_tracks(p),
            Item::Artist(_) | Item::Station(_) | Item::Category(_) | Item::Show(_) => Ok(Vec::new()),
        })
    }
    fn credits(&mut self, song_id: &str) -> Result<Vec<Credit>, String> {
        self.with(|c| c.song_credits(song_id))
    }
    fn song_links(&mut self, song_id: &str) -> Result<(Option<String>, Option<String>), String> {
        self.with(|c| c.song_links(song_id))
    }
    fn station_for(&mut self, item: &Item) -> Result<Option<Station>, String> {
        self.with(|c| c.station_for(item))
    }
    fn storefront(&mut self) -> Result<String, String> {
        self.with(|c| Ok(c.storefront.clone()))
    }
    fn copy_to_clipboard(&mut self, text: &str) -> Result<(), String> {
        copy_to_clipboard(text)
    }
    fn pin(&mut self, item: &Item, pin: bool) -> Result<(), String> {
        self.with(|c| if pin { c.pin(item) } else { c.unpin(item) })
    }
}

/// What clip.exe reads for `text`: plain ASCII as is (any code page reads it the same), anything
/// else as UTF-16 with a byte order mark, which clip.exe takes as Unicode.
pub fn clip_bytes(text: &str) -> Vec<u8> {
    if text.is_ascii() {
        return text.as_bytes().to_vec();
    }
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend(unit.to_le_bytes());
    }
    bytes
}

/// Puts `text` on the Windows clipboard with clip.exe (no window), on the worker thread.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::io::Write;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child = Command::new("clip.exe")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("clip.exe did not start ({e})"))?;
        let written = child.stdin.take().map(|mut stdin| stdin.write_all(&clip_bytes(text)));
        let status = child.wait().map_err(|e| format!("clip.exe did not finish ({e})"))?;
        match written {
            Some(Ok(())) if status.success() => Ok(()),
            Some(Err(e)) => Err(format!("clip.exe did not take the text ({e})")),
            _ => Err(format!("clip.exe failed ({status})")),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Err("there is no clipboard here".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FakeCatalog;
    use crate::engine::RecordingEngine;
    use crate::state::Saved;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use prestissimo_apple::{Album, Artist};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::cell::RefCell;
    use std::rc::Rc;

    type TestApp = App<FakeCatalog, RecordingEngine>;
    type Sent = Rc<RefCell<Vec<Request>>>;

    const HEART: &str = "♥";

    /// Made-up songs: catalogue ids `c<i>`, library ids `i.<i>` when `in_library`.
    fn song(i: usize, in_library: bool) -> Song {
        Song {
            catalog_id: Some(format!("c{i}")),
            library_id: in_library.then(|| format!("i.{i}")),
            name: format!("Song {i:03}"),
            artist: format!("Artist {}", i % 3),
            album: format!("Album {}", i / 4),
            album_artist: Some(format!("Artist {}", i / 4)),
            duration_ms: 200_000,
            track_number: Some((i % 4) as u32 + 1),
            ..Song::default()
        }
    }

    fn songs(n: usize) -> Vec<Song> {
        (0..n).map(|i| song(i, true)).collect()
    }

    fn editable(name: &str) -> Playlist {
        Playlist { name: name.into(), can_edit: true, ..Playlist::default() }
    }

    /// Ten songs, two editable playlists and one that is not (Apple's own).
    fn catalog() -> FakeCatalog {
        FakeCatalog::new(songs(10))
            .with_playlist(editable("Road Trip"), vec![0, 1, 2])
            .with_playlist(Playlist { name: "Apple's Mix".into(), can_edit: false, ..Playlist::default() }, vec![3])
            .with_playlist(editable("Quiet Hours"), vec![4])
    }

    /// An app on the Songs view (10 rows) with a recording fake worker; the sender feeds it
    /// outcomes as the worker would.
    fn app_with(catalog: FakeCatalog) -> (TestApp, Sent, Sender<Outcome>) {
        let mut app = App::new(catalog, RecordingEngine::default(), Saved::default()).with_seed(7);
        app.set_rows(10);
        let sent: Sent = Rc::new(RefCell::new(Vec::new()));
        let (tx, rx) = mpsc::channel();
        let s = sent.clone();
        app.set_actions(move |r| s.borrow_mut().push(r), rx);
        go(&mut app, View::Songs);
        app.engine_mut().take_sent();
        (app, sent, tx)
    }

    fn key(app: &mut TestApp, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        app.prepare();
    }

    /// Switches to `view` with its digit key, wherever it is in the tab order.
    fn go(app: &mut TestApp, view: View) {
        let i = View::ALL.iter().position(|v| *v == view).expect("a view with a key");
        key(app, KeyCode::Char((b'1' + i as u8) as char));
        assert_eq!(app.view(), view);
    }

    fn typed(app: &mut TestApp, s: &str) {
        for c in s.chars() {
            key(app, KeyCode::Char(c));
        }
    }

    /// The requests sent other than ratings reads, taken (ratings reads are dropped).
    fn taken(sent: &Sent) -> Vec<Request> {
        sent.borrow_mut().drain(..).filter(|r| !matches!(r, Request::Ratings { .. })).collect()
    }

    fn menu_labels(app: &TestApp) -> Vec<&'static str> {
        match app.actions_mode() {
            Mode::Menu(m) => m.choices.iter().map(|c| c.label()).collect(),
            other => panic!("no menu open: {other:?}"),
        }
    }

    /// `.`, then down to `label`, then Enter.
    fn pick(app: &mut TestApp, label: &str) {
        key(app, KeyCode::Char('.'));
        let labels = menu_labels(app);
        let at = labels.iter().position(|l| *l == label).unwrap_or_else(|| panic!("{label} not in {labels:?}"));
        for _ in 0..at {
            key(app, KeyCode::Down);
        }
        key(app, KeyCode::Enter);
    }

    /// The app hearing from the worker as it does: outcomes first, then the ActionDone.
    fn answered(app: &mut TestApp, outcomes: &Sender<Outcome>, sent: Vec<Outcome>, message: &str, library_changed: bool) {
        for o in sent {
            outcomes.send(o).unwrap();
        }
        app.action_done(message.to_string(), library_changed);
    }

    fn screen(app: &TestApp, w: u16, h: u16) -> Vec<String> {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        crate::ui::draw(&mut buf, area, app);
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>()).collect()
    }

    fn msg(text: &str, library_changed: bool) -> Reply {
        Reply::Done { message: text.into(), library_changed }
    }

    // ---- which choices, where ----

    #[test]
    fn each_kind_and_library_state_offers_only_what_applies() {
        use Choice::*;
        let lib_song = Item::Song(song(1, true));
        assert_eq!(
            choices(&lib_song, Rating::None),
            [PlayNext, PlayLast, Favourite, SuggestLess, DeleteFromLibrary, AddToPlaylist, GoToArtist, GoToAlbum, CreateStation, ViewCredits, CopyLink]
        );
        let catalog_song = Item::Song(song(2, false));
        assert_eq!(
            choices(&catalog_song, Rating::None),
            [PlayNext, PlayLast, Favourite, SuggestLess, AddToLibrary, AddToPlaylist, GoToArtist, GoToAlbum, CreateStation, ViewCredits, CopyLink]
        );
        // An upload: in the library, not on Apple Music, so it neither plays nor has a page.
        let upload = Item::Song(Song { catalog_id: None, ..song(3, true) });
        assert_eq!(choices(&upload, Rating::None), [Favourite, SuggestLess, DeleteFromLibrary, AddToPlaylist]);
        // The rating decides Favourite or Remove from Favourites; Suggest Less goes once given.
        assert!(choices(&lib_song, Rating::Love).contains(&Unfavourite));
        assert!(!choices(&lib_song, Rating::Love).contains(&Favourite));
        assert!(!choices(&lib_song, Rating::Dislike).contains(&SuggestLess));
        assert!(choices(&lib_song, Rating::Dislike).contains(&Favourite));

        let lib_album = Item::Album(Album { library_id: Some("l.1".into()), name: "A".into(), ..Album::default() });
        assert_eq!(choices(&lib_album, Rating::None), [PlayNext, PlayLast, Favourite, SuggestLess, DeleteFromLibrary, AddToPlaylist]);
        let lib_album_on_am = Item::Album(Album { catalog_id: Some("900".into()), library_id: Some("l.1".into()), ..Album::default() });
        assert_eq!(
            choices(&lib_album_on_am, Rating::None),
            [PlayNext, PlayLast, Favourite, SuggestLess, DeleteFromLibrary, AddToPlaylist, GoToArtist, CreateStation, CopyLink]
        );
        let catalog_album = Item::Album(Album { catalog_id: Some("900".into()), ..Album::default() });
        assert_eq!(
            choices(&catalog_album, Rating::None),
            [PlayNext, PlayLast, Favourite, SuggestLess, AddToLibrary, AddToPlaylist, GoToArtist, CreateStation, CopyLink]
        );

        let lib_playlist = Item::Playlist(Playlist { library_id: Some("p.1".into()), ..Playlist::default() });
        assert_eq!(choices(&lib_playlist, Rating::None), [PlayNext, PlayLast, Favourite, SuggestLess, DeleteFromLibrary, AddToPlaylist]);
        let catalog_playlist = Item::Playlist(Playlist { catalog_id: Some("pl.1".into()), ..Playlist::default() });
        assert_eq!(choices(&catalog_playlist, Rating::Love), [PlayNext, PlayLast, Unfavourite, SuggestLess, AddToLibrary, AddToPlaylist, CopyLink]);

        let artist = Item::Artist(Artist { catalog_id: Some("77".into()), name: "Made Up Band".into(), ..Artist::default() });
        assert_eq!(choices(&artist, Rating::None), [Favourite, GoToArtist, CreateStation, CopyLink]);
        assert_eq!(choices(&artist, Rating::Love), [Unfavourite, GoToArtist, CreateStation, CopyLink]);
        // A library artist known by name only goes to what the library holds of them.
        assert_eq!(choices(&Item::Artist(Artist { name: "Library Only".into(), ..Artist::default() }), Rating::None), [GoToArtist]);
        assert!(choices(&Item::Artist(Artist::default()), Rating::None).is_empty());
        let station = Item::Station(Station { id: "ra.1".into(), name: "Made Up Radio".into(), ..Station::default() });
        assert_eq!(choices(&station, Rating::None), [CopyLink]);
        assert!(choices(&Item::Station(Station::default()), Rating::None).is_empty());
        // A browse category and a radio show open; an episode queues.
        let category = Item::Category(prestissimo_apple::browse::Category { id: "20".into(), name: "Made Up Genre".into(), ..Default::default() });
        assert_eq!(choices(&category, Rating::None), [Open]);
        let show = Item::Show(Show { id: "9100".into(), name: "Made Up Show".into(), ..Show::default() });
        assert_eq!(choices(&show, Rating::None), [Open]);
        let episode = Item::Show(Show { id: "ra.ep".into(), name: "Episode".into(), episode: true, ..Show::default() });
        assert_eq!(choices(&episode, Rating::None), [PlayNext, PlayLast]);
        // A radio entry of the queue kept as a song: never a song's choices. An episode (it has a
        // length) queues; a live broadcast has nothing.
        let live = Item::Song(Song { catalog_id: Some("ra.978194965".into()), name: "Made Up Live".into(), ..Song::default() });
        assert!(choices(&live, Rating::None).is_empty());
        let queued_episode = Item::Song(Song { catalog_id: Some("ra.ep".into()), duration_ms: 3_600_000, ..Song::default() });
        assert_eq!(choices(&queued_episode, Rating::None), [PlayNext, PlayLast]);
        assert_eq!(rated_kind(&live), None, "radio has no rating to ask about");
    }

    #[test]
    fn radio_entries_are_never_written_or_looked_up_as_songs() {
        let mut d = FakeDoer::default();
        let live = Song { catalog_id: Some("ra.978194965".into()), name: "Made Up Live".into(), ..Song::default() };
        let item = Item::Song(live.clone());
        let playlist = Playlist { library_id: Some("p.1".into()), name: "Mine".into(), ..Playlist::default() };
        for request in [
            Request::Rate { item: item.clone(), rating: Rating::Love },
            Request::AddToLibrary(item.clone()),
            Request::DeleteFromLibrary(item.clone()),
            Request::AddToPlaylist { playlist: playlist.clone(), item: item.clone(), songs: None },
            Request::CreatePlaylist { name: "New".into(), item: item.clone(), songs: None },
            Request::Credits(live.clone()),
            Request::GoToArtist(item.clone()),
            Request::GoToAlbum(live.clone()),
            Request::CreateStation(item.clone()),
            Request::CopyLink(item.clone()),
            Request::Pin(item.clone()),
            Request::Unpin(item.clone()),
        ] {
            let replies = answer(&mut d, request.clone());
            assert!(matches!(replies.as_slice(), [Reply::Done { message, library_changed: false }] if message.contains("is radio")), "{request:?}: {replies:?}");
        }
        assert!(d.calls.is_empty(), "nothing reached Apple Music: {:?}", d.calls);
        // Radio among the songs given for a playlist is left out.
        let real = song(5, false);
        let _ = answer(&mut d, Request::AddToPlaylist { playlist, item: Item::Song(real.clone()), songs: Some(vec![live, real]) });
        assert_eq!(d.calls, ["add_to_playlist p.1 1"]);
    }

    #[test]
    fn the_menu_is_for_the_row_under_the_cursor_or_else_the_playing_song() {
        let (mut app, _sent, _tx) = app_with(catalog());
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Char('.'));
        let Mode::Menu(m) = app.actions_mode() else { panic!("a menu") };
        assert_eq!(m.target, Target { item: Item::Song(song(1, true)), now_playing: false });
        assert_eq!(m.selected, 0);
        // Arrows move, never past the ends; Esc closes and the keys are the list's again.
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::End);
        let n = menu_labels(&app).len();
        assert!(matches!(app.actions_mode(), Mode::Menu(m) if m.selected == n - 1));
        key(&mut app, KeyCode::Down);
        assert!(matches!(app.actions_mode(), Mode::Menu(m) if m.selected == n - 1));
        key(&mut app, KeyCode::Esc);
        assert!(!app.actions_open());
        key(&mut app, KeyCode::Down);
        assert_eq!(app.songs.cursor.selected, 2, "the arrows move the list again");

        // Albums and playlists themselves, on their views.
        go(&mut app, View::Albums);
        key(&mut app, KeyCode::Char('.'));
        assert!(matches!(app.actions_mode(), Mode::Menu(m) if matches!(m.target.item, Item::Album(_))));
        key(&mut app, KeyCode::Esc);
        go(&mut app, View::Playlists);
        key(&mut app, KeyCode::Char('.'));
        assert!(matches!(app.actions_mode(), Mode::Menu(m) if matches!(&m.target.item, Item::Playlist(p) if p.name == "Road Trip")));
        key(&mut app, KeyCode::Esc);

        // An empty queue: nothing selected, nothing playing.
        go(&mut app, View::Queue);
        key(&mut app, KeyCode::Char('.'));
        assert!(!app.actions_open());
        assert_eq!(app.status(), Some("Nothing selected and nothing playing"));
        // Something playing, nothing selected (an empty search): the menu is for the playing song.
        go(&mut app, View::Songs);
        assert_eq!(app.songs.cursor.selected, 2, "the list kept its place");
        key(&mut app, KeyCode::Enter);
        go(&mut app, View::Search);
        key(&mut app, KeyCode::Char('.'));
        let Mode::Menu(m) = app.actions_mode() else { panic!("a menu for the playing song") };
        assert!(m.target.now_playing);
        assert_eq!(item_name(&m.target.item), "Song 002");
    }

    // ---- every choice sends the right request ----

    #[test]
    fn every_choice_on_a_library_song_sends_its_request() {
        let (mut app, sent, _tx) = app_with(catalog());
        key(&mut app, KeyCode::Down); // Song 001
        let it = Item::Song(song(1, true));
        let cases: [(&str, Request); 7] = [
            ("Favourite", Request::Rate { item: it.clone(), rating: Rating::Love }),
            ("Suggest Less", Request::Rate { item: it.clone(), rating: Rating::Dislike }),
            ("Go to Artist", Request::GoToArtist(it.clone())),
            ("Go to Album", Request::GoToAlbum(song(1, true))),
            ("Create Station", Request::CreateStation(it.clone())),
            ("View Credits", Request::Credits(song(1, true))),
            ("Copy Link", Request::CopyLink(it.clone())),
        ];
        for (label, request) in cases {
            pick(&mut app, label);
            assert_eq!(taken(&sent), [request], "{label}");
            if label == "View Credits" {
                assert!(matches!(app.actions_mode(), Mode::Credits(c) if c.state == CreditsState::Loading));
                key(&mut app, KeyCode::Esc);
            }
            assert!(!app.actions_open(), "{label} closes the menu");
        }
        // Play Next and Play Last need nothing from Apple Music for a library song.
        pick(&mut app, "Play Last");
        pick(&mut app, "Play Next");
        assert!(taken(&sent).is_empty());
        let queued: Vec<_> = app.queue().entries().iter().map(|e| e.song.name.clone()).collect();
        assert_eq!(queued, ["Song 001", "Song 001"]);
        assert_eq!(app.status(), Some("Playing next: \"Song 001\""));
        // Once it is a Favourite, the menu offers to remove it.
        app.set_song_rating("c1".into(), Rating::Love);
        pick(&mut app, "Remove from Favourites");
        assert_eq!(taken(&sent), [Request::Rate { item: it, rating: Rating::None }]);
    }

    #[test]
    fn apple_music_items_are_added_to_the_library_and_their_songs_fetched_to_queue() {
        let (mut app, sent, tx) = app_with(catalog());
        let catalog_song = Target { item: Item::Song(song(40, false)), now_playing: false };
        app.choose(catalog_song.clone(), Choice::AddToLibrary);
        assert_eq!(taken(&sent), [Request::AddToLibrary(catalog_song.item)]);
        // An Apple Music album's songs are not at hand: the worker fetches them, then they queue.
        let album = Item::Album(Album { catalog_id: Some("900".into()), name: "Made Up Album".into(), ..Album::default() });
        app.choose(Target { item: album.clone(), now_playing: false }, Choice::PlayNext);
        assert_eq!(taken(&sent), [Request::Enqueue { item: album, next: true }]);
        assert_eq!(app.status(), Some("Getting the songs of \"Made Up Album\"..."));
        let tracks = vec![song(50, false), Song { catalog_id: None, ..song(51, false) }, song(52, false)];
        answered(&mut app, &tx, vec![Outcome::Enqueue { songs: tracks, next: true }], "", false);
        assert_eq!(app.queue().len(), 2, "the unplayable track stays out");
        assert_eq!(app.status(), Some("Playing next: 2 songs"));
        // A library album's songs are at hand: queued at once, nothing asked.
        go(&mut app, View::Albums);
        pick(&mut app, "Play Last");
        assert!(taken(&sent).is_empty());
        assert_eq!(app.queue().len(), 6, "Album 0 has four songs");
        // A library playlist: Delete from Library is offered (and confirmed first).
        go(&mut app, View::Playlists);
        pick(&mut app, "Delete from Library");
        assert!(matches!(app.actions_mode(), Mode::Confirm(_)));
        key(&mut app, KeyCode::Char('y'));
        assert!(matches!(&taken(&sent)[..], [Request::DeleteFromLibrary(Item::Playlist(p))] if p.name == "Road Trip"));
    }

    #[test]
    fn on_a_page_the_menu_is_for_the_shelf_item_or_the_track_selected() {
        use prestissimo_apple::browse::{Page, Shelf};
        let (mut app, sent, _tx) = app_with(catalog());
        let album = Album { catalog_id: Some("900".into()), name: "Made Up Album".into(), ..Album::default() };
        let shelf = Shelf { title: "Albums".into(), items: vec![Item::Album(album.clone()), Item::Song(song(60, false))] };
        let page = Page { title: "Made Up Artist".into(), shelves: vec![shelf], ..Page::default() };
        // Opened over the Songs view, as Go to Artist opens one.
        app.pages.stack.push(crate::app::pages::PageView::local("artist:1".into(), page, vec![song(61, false)], None));
        sent.borrow_mut().clear();
        app.dirty = true;
        app.prepare();
        let asked: Vec<String> = sent.borrow_mut().drain(..).flat_map(|r| if let Request::Ratings { ids, .. } = r { ids } else { Vec::new() }).collect();
        assert!(asked.contains(&"c61".to_string()), "the track list's songs on screen: {asked:?}");
        assert!(!asked.contains(&"c60".to_string()), "not the shelf's cards (they draw no heart): {asked:?}");
        key(&mut app, KeyCode::Char('.'));
        assert!(matches!(app.actions_mode(), Mode::Menu(m) if m.target.item == Item::Album(album.clone())), "{:?}", app.actions_mode());
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Char('.'));
        assert!(matches!(app.actions_mode(), Mode::Menu(m) if m.target.item == Item::Song(song(61, false))), "{:?}", app.actions_mode());
    }

    #[test]
    fn an_artist_opens_its_page_without_a_lookup_and_a_station_found_plays() {
        use crate::app::pages::BrowseRequest;
        let (mut app, sent, tx) = app_with(catalog());
        // The pages' browse source, recording what is asked of it.
        let browsed: Rc<RefCell<Vec<BrowseRequest>>> = Rc::default();
        let log = browsed.clone();
        app.set_browse_source(move |r| log.borrow_mut().push(r));
        let took = |b: &Rc<RefCell<Vec<BrowseRequest>>>| std::mem::take(&mut *b.borrow_mut());
        took(&browsed);

        // Go to Artist on an artist: their page opens on the stack, asked of the browse source.
        let artist = Item::Artist(Artist { catalog_id: Some("77".into()), name: "Made Up Band".into(), ..Artist::default() });
        app.choose(Target { item: artist.clone(), now_playing: false }, Choice::GoToArtist);
        assert!(taken(&sent).is_empty(), "an artist's own page needs no lookup");
        assert_eq!(took(&browsed), [BrowseRequest::Page("artist:77".into())]);
        assert_eq!(app.pages.stack.last().map(|p| p.key.as_str()), Some("artist:77"));
        assert_eq!(app.shown_page().map(|p| p.key.as_str()), Some("artist:77"));

        // Go to Album found by the worker (Outcome::Open): that page opens on top.
        answered(&mut app, &tx, vec![Outcome::Open("album:900".into())], "", false);
        assert_eq!(took(&browsed), [BrowseRequest::Page("album:900".into())]);
        let keys: Vec<&str> = app.pages.stack.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys, ["artist:77", "album:900"]);

        // Create Station: the station found plays (its songs are asked for).
        app.choose(Target { item: artist.clone(), now_playing: false }, Choice::CreateStation);
        assert_eq!(taken(&sent), [Request::CreateStation(artist)]);
        let station = Station { id: "ra.77".into(), name: "Made Up Band Station".into(), ..Station::default() };
        answered(&mut app, &tx, vec![Outcome::Station(station.clone())], "", false);
        assert_eq!(took(&browsed), [BrowseRequest::StationTracks("ra.77".into())]);
        assert_eq!(app.pages.station.as_ref().map(|s| &s.station), Some(&station));
        assert_eq!(app.status(), Some("Starting Made Up Band Station..."));
    }

    #[test]
    fn without_a_worker_the_menu_says_so_and_local_choices_still_work() {
        let mut app = App::new(catalog(), RecordingEngine::default(), Saved::default());
        app.set_rows(10);
        go(&mut app, View::Songs);
        pick(&mut app, "Favourite");
        assert!(!app.actions_open());
        assert!(app.status().is_some_and(|s| s.starts_with("Not available")), "{:?}", app.status());
        pick(&mut app, "Play Last");
        assert_eq!(app.queue().len(), 1);
    }

    // ---- delete, picker, name ----

    #[test]
    fn delete_from_library_is_confirmed_first() {
        let (mut app, sent, _tx) = app_with(catalog());
        pick(&mut app, "Delete from Library");
        assert!(matches!(app.actions_mode(), Mode::Confirm(t) if t.item == Item::Song(song(0, true))));
        assert!(taken(&sent).is_empty(), "nothing deleted before the answer");
        let text = screen(&app, 90, 30).join("\n");
        assert!(text.contains("Delete \"Song 000\" from your library?") && text.contains("y delete"), "{text}");
        // Esc or n keeps it; other keys wait for the answer (and do nothing else). Enter is one
        // of them: it chose Delete in the menu, so a held Enter (auto-repeat) never deletes.
        key(&mut app, KeyCode::Char('q'));
        assert!(matches!(app.actions_mode(), Mode::Confirm(_)) && !app.should_quit());
        for _ in 0..5 {
            key(&mut app, KeyCode::Enter);
        }
        assert!(matches!(app.actions_mode(), Mode::Confirm(_)), "Enter does not answer");
        assert!(taken(&sent).is_empty(), "nothing deleted by Enter");
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(matches!(app.actions_mode(), Mode::Confirm(_)) && taken(&sent).is_empty(), "Ctrl+Y is not y");
        key(&mut app, KeyCode::Esc);
        assert!(!app.actions_open());
        pick(&mut app, "Delete from Library");
        key(&mut app, KeyCode::Char('n'));
        assert!(!app.actions_open());
        assert!(taken(&sent).is_empty());
        // y deletes.
        pick(&mut app, "Delete from Library");
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(taken(&sent), [Request::DeleteFromLibrary(Item::Song(song(0, true)))]);
        assert_eq!(app.status(), Some("Deleting \"Song 000\" from your library..."));
    }

    #[test]
    fn add_to_playlist_picks_an_editable_playlist_or_names_a_new_one() {
        let (mut app, sent, _tx) = app_with(catalog());
        key(&mut app, KeyCode::Down);
        pick(&mut app, "Add to Playlist");
        let Mode::Picker(p) = app.actions_mode() else { panic!("the picker") };
        let names: Vec<&str> = p.playlists.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Road Trip", "Quiet Hours"], "editable library playlists only");
        let text = screen(&app, 90, 30).join("\n");
        assert!(text.contains("+ New Playlist") && text.contains("Quiet Hours") && !text.contains("Apple's Mix"), "{text}");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        let Request::AddToPlaylist { playlist, item, songs } = taken(&sent).remove(0) else { panic!("add to playlist") };
        assert_eq!((playlist.name.as_str(), item, songs), ("Quiet Hours", Item::Song(song(1, true)), Some(vec![song(1, true)])));

        // New Playlist: a name on one line. Empty is not a name; keys are text there.
        pick(&mut app, "Add to Playlist");
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.actions_mode(), Mode::Naming(_)));
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.actions_mode(), Mode::Naming(_)), "an empty name waits");
        typed(&mut app, "Late Nightq");
        key(&mut app, KeyCode::Backspace);
        app.handle_paste(" Drive");
        assert!(!app.should_quit() && !app.muted(), "q and m were text");
        let area = Rect::new(0, 0, 90, 30);
        let mut buf = Buffer::empty(area);
        let at = crate::ui::draw(&mut buf, area, &app).expect("the caret is in the name");
        let row: String = (0..90).map(|x| buf[(x, at.y)].symbol()).collect();
        assert!(row.contains("Name: Late Night Drive"), "{row}");
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            taken(&sent),
            [Request::CreatePlaylist { name: "Late Night Drive".into(), item: Item::Song(song(1, true)), songs: Some(vec![song(1, true)]) }]
        );
        assert!(!app.actions_open());

        // Esc anywhere cancels; a playlist is never offered to itself.
        go(&mut app, View::Playlists);
        pick(&mut app, "Add to Playlist");
        assert!(matches!(app.actions_mode(), Mode::Picker(p) if p.playlists.iter().all(|p| p.name != "Road Trip")));
        key(&mut app, KeyCode::Enter);
        typed(&mut app, "x");
        key(&mut app, KeyCode::Esc);
        assert!(!app.actions_open());
        assert!(taken(&sent).is_empty());
    }

    // ---- credits ----

    #[test]
    fn credits_load_into_a_scrollable_overlay() {
        let (mut app, sent, tx) = app_with(catalog());
        pick(&mut app, "View Credits");
        taken(&sent);
        let text = screen(&app, 90, 30).join("\n");
        assert!(text.contains("Loading credits..."), "{text}");
        // An answer for another song is not this one's.
        let credits: Vec<Credit> =
            (0..10).map(|i| Credit { role: format!("Role {i}"), names: vec![format!("Person {i}a"), format!("Person {i}b")] }).collect();
        answered(&mut app, &tx, vec![Outcome::Credits { key: "c99".into(), credits: Ok(credits.clone()) }], "", false);
        assert!(matches!(app.actions_mode(), Mode::Credits(c) if c.state == CreditsState::Loading));
        answered(&mut app, &tx, vec![Outcome::Credits { key: "c0".into(), credits: Ok(credits) }], "", false);
        let len = 10 * 3 + 9; // a role and two names each, a blank line between roles
        assert!(matches!(app.actions_mode(), Mode::Credits(c) if matches!(&c.state, CreditsState::Lines(l) if l.len() == len)));
        let scroll = |app: &TestApp| match app.actions_mode() {
            Mode::Credits(c) => c.scroll,
            _ => panic!("closed"),
        };
        let rows = app.rows();
        key(&mut app, KeyCode::Down);
        assert_eq!(scroll(&app), 1);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Up);
        assert_eq!(scroll(&app), 0);
        key(&mut app, KeyCode::PageDown);
        assert_eq!(scroll(&app), rows);
        key(&mut app, KeyCode::End);
        assert_eq!(scroll(&app), len - rows, "the last screenful ends with the last line");
        key(&mut app, KeyCode::Down);
        assert_eq!(scroll(&app), len - rows);
        let text = screen(&app, 90, 30).join("\n");
        assert!(text.contains("Person 9b") && !text.contains("Role 0"), "{text}");
        key(&mut app, KeyCode::Home);
        let text = screen(&app, 90, 30).join("\n");
        assert!(text.contains("Role 0") && text.contains("Person 0a") && !text.contains("Person 9b"), "{text}");
        key(&mut app, KeyCode::Esc);
        assert!(!app.actions_open());
        // A failure says why, in the overlay.
        pick(&mut app, "View Credits");
        answered(&mut app, &tx, vec![Outcome::Credits { key: "c0".into(), credits: Err("offline".into()) }], "", false);
        assert!(screen(&app, 90, 30).join("\n").contains("offline"));
    }

    // ---- ratings and hearts ----

    #[test]
    fn ratings_are_asked_for_the_rows_on_screen_in_batches_once_each() {
        let (mut app, sent, tx) = app_with(FakeCatalog::new(songs(200)));
        let asked = |sent: &Sent| -> Vec<String> {
            sent.borrow_mut()
                .drain(..)
                .flat_map(|r| match r {
                    Request::Ratings { kind: Rated::Song, ids } => ids,
                    other => panic!("only ratings: {other:?}"),
                })
                .collect()
        };
        // Asked when the view opened: the rows on screen (and one more), once.
        let first = asked(&sent);
        assert_eq!(first, (0..11).map(|i| format!("c{i}")).collect::<Vec<_>>());
        go(&mut app, View::Albums);
        go(&mut app, View::Songs);
        assert!(asked(&sent).is_empty(), "never twice");
        key(&mut app, KeyCode::PageDown);
        let ids = asked(&sent);
        assert_eq!(ids, (11..21).map(|i| format!("c{i}")).collect::<Vec<_>>());
        // Answers fill the cache; a failure lets the rest be asked again later, not at once.
        for id in &ids[..5] {
            app.set_song_rating(id.clone(), Rating::None);
        }
        answered(&mut app, &tx, vec![Outcome::RatingsFailed(ids[5..].to_vec())], "", false);
        // The same rows drawn again (the frame after a key that changed something).
        let redraw = |app: &mut TestApp| {
            app.dirty = true;
            app.prepare();
        };
        redraw(&mut app);
        assert!(asked(&sent).is_empty(), "quiet for a while after a failure");
        app.actions.quiet_until = Some(Instant::now() - Duration::from_millis(1));
        redraw(&mut app);
        assert_eq!(asked(&sent), ids[5..].to_vec());
        // A screen taller than a batch asks in batches.
        app.set_rows(120);
        key(&mut app, KeyCode::End);
        let batches: Vec<usize> = sent.borrow().iter().map(|r| if let Request::Ratings { ids, .. } = r { ids.len() } else { 0 }).collect();
        assert!(batches.len() >= 2 && batches.iter().all(|&n| n <= RATINGS_BATCH), "{batches:?}");
    }

    #[test]
    fn favourite_songs_show_a_heart_in_lists_and_the_now_playing_bar() {
        let (mut app, sent, _tx) = app_with(catalog());
        let (n, inbox) = crate::inbox::inbox();
        app.set_inbox(inbox);
        n.send(Update::SongRating { song_id: "c1".into(), rating: Rating::Love });
        n.send(Update::SongRating { song_id: "c2".into(), rating: Rating::Dislike });
        app.poll_inbox();
        assert_eq!(app.song_rating(&song(1, true)), Rating::Love);
        let lines = screen(&app, 90, 30);
        let row = |name: &str| lines.iter().find(|l| l.contains(name)).cloned().unwrap_or_default();
        assert!(row("Song 001").contains(HEART), "{}", row("Song 001"));
        assert!(!row("Song 002").contains(HEART) && !row("Song 000").contains(HEART));
        // Playing it: the now-playing bar has the heart too.
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        let lines = screen(&app, 90, 30);
        let bar = &lines[30 - 3];
        assert!(bar.contains("Song 001") && bar.contains(HEART), "{bar}");
        // A rating change updates it: no longer a Favourite, no heart anywhere.
        taken(&sent);
        pick(&mut app, "Remove from Favourites");
        assert_eq!(taken(&sent), [Request::Rate { item: Item::Song(song(1, true)), rating: Rating::None }]);
        app.set_song_rating("c1".into(), Rating::None);
        let lines = screen(&app, 90, 30);
        assert!(!lines.iter().any(|l| l.contains(HEART)), "{lines:#?}");
    }

    #[test]
    fn a_rating_that_arrives_while_the_menu_is_open_changes_it_in_place() {
        let (mut app, sent, _tx) = app_with(catalog());
        key(&mut app, KeyCode::Char('.'));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        assert_eq!(menu_labels(&app)[2], "Favourite");
        app.set_song_rating("c0".into(), Rating::Love);
        assert_eq!(menu_labels(&app)[2], "Remove from Favourites");
        assert!(matches!(app.actions_mode(), Mode::Menu(m) if m.selected == 2), "still on the same entry");
        // An album's rating is asked for when its menu opens.
        key(&mut app, KeyCode::Esc);
        go(&mut app, View::Albums);
        sent.borrow_mut().clear();
        key(&mut app, KeyCode::Char('.'));
        let asked: Vec<Request> = sent.borrow_mut().drain(..).collect();
        assert!(matches!(&asked[..], [Request::Ratings { kind: Rated::Album, ids }] if ids.len() == 1), "{asked:?}");
    }

    // ---- mute ----

    #[test]
    fn m_mutes_and_unmutes_and_the_volume_comes_back() {
        let (mut app, _sent, _tx) = app_with(catalog());
        assert_eq!(app.volume_percent(), 50);
        key(&mut app, KeyCode::Char('m'));
        assert!(app.muted());
        assert_eq!(app.engine_mut().take_sent(), [Command::SetVolume { volume: 0.0 }]);
        assert_eq!(app.saved().volume, 0.5, "the saved volume is the real one");
        assert!(screen(&app, 90, 30)[30 - 3].contains("muted"));
        key(&mut app, KeyCode::Char('m'));
        assert!(!app.muted());
        assert_eq!(app.engine_mut().take_sent(), [Command::SetVolume { volume: 0.5 }]);
        assert!(screen(&app, 90, 30)[30 - 3].contains("vol 50%"));
        // A volume key while muted unmutes first, as on the web.
        key(&mut app, KeyCode::Char('m'));
        app.engine_mut().take_sent();
        key(&mut app, KeyCode::Char('+'));
        assert!(!app.muted());
        assert_eq!(app.engine_mut().take_sent(), [Command::SetVolume { volume: 0.5 }, Command::SetVolume { volume: 0.55 }]);
        // Even at full volume, where + changes nothing else.
        let mut loud = App::new(catalog(), RecordingEngine::default(), Saved { volume: 1.0, ..Saved::default() });
        key(&mut loud, KeyCode::Char('m'));
        loud.engine_mut().take_sent();
        key(&mut loud, KeyCode::Char('+'));
        assert!(!loud.muted());
        assert_eq!(loud.engine_mut().take_sent(), [Command::SetVolume { volume: 1.0 }]);
    }

    // ---- the worker ----

    /// A fake Apple Music: records every call, answers from what the test set. Never the network.
    #[derive(Default)]
    struct FakeDoer {
        calls: Vec<String>,
        fail: Option<String>,
        ratings: Vec<(String, Rating)>,
        tracks: Vec<Song>,
        links: (Option<String>, Option<String>),
        station: Option<Station>,
        credits: Vec<Credit>,
        copied: Vec<String>,
    }

    impl FakeDoer {
        fn result(&self) -> Result<(), String> {
            self.fail.clone().map_or(Ok(()), Err)
        }
    }

    impl Doer for FakeDoer {
        fn ratings(&mut self, kind: Rated, ids: &[String]) -> Result<Vec<(String, Rating)>, String> {
            self.calls.push(format!("ratings {kind:?} {}", ids.join(",")));
            self.result().map(|()| self.ratings.clone())
        }
        fn rate(&mut self, item: &Item, rating: Rating) -> Result<(), String> {
            self.calls.push(format!("rate {} {rating:?}", item_name(item)));
            self.result()
        }
        fn add_to_library(&mut self, item: &Item) -> Result<(), String> {
            self.calls.push(format!("add {}", item_name(item)));
            self.result()
        }
        fn delete_from_library(&mut self, item: &Item) -> Result<(), String> {
            self.calls.push(format!("delete {}", item_name(item)));
            self.result()
        }
        fn add_to_playlist(&mut self, playlist_id: &str, songs: &[Song]) -> Result<(), String> {
            self.calls.push(format!("add_to_playlist {playlist_id} {}", songs.len()));
            self.result()
        }
        fn create_playlist(&mut self, name: &str, songs: &[Song]) -> Result<Playlist, String> {
            self.calls.push(format!("create_playlist {name} {}", songs.len()));
            self.result().map(|()| editable(name))
        }
        fn tracks(&mut self, item: &Item) -> Result<Vec<Song>, String> {
            self.calls.push(format!("tracks {}", item_name(item)));
            self.result().map(|()| self.tracks.clone())
        }
        fn credits(&mut self, song_id: &str) -> Result<Vec<Credit>, String> {
            self.calls.push(format!("credits {song_id}"));
            self.result().map(|()| self.credits.clone())
        }
        fn song_links(&mut self, song_id: &str) -> Result<(Option<String>, Option<String>), String> {
            self.calls.push(format!("song_links {song_id}"));
            self.result().map(|()| self.links.clone())
        }
        fn station_for(&mut self, item: &Item) -> Result<Option<Station>, String> {
            self.calls.push(format!("station_for {}", item_name(item)));
            self.result().map(|()| self.station.clone())
        }
        fn storefront(&mut self) -> Result<String, String> {
            self.calls.push("storefront".into());
            self.result().map(|()| "us".to_string())
        }
        fn copy_to_clipboard(&mut self, text: &str) -> Result<(), String> {
            self.calls.push("copy".into());
            self.copied.push(text.to_string());
            self.result()
        }
    }

    #[test]
    fn the_worker_calls_apple_music_once_per_request_and_says_how_it_went() {
        let s = Item::Song(song(1, true));
        let album = Item::Album(Album { catalog_id: Some("900".into()), name: "Made Up Album".into(), ..Album::default() });
        let list = Playlist { library_id: Some("p.1".into()), ..editable("Road Trip") };
        let mut d = FakeDoer { tracks: vec![song(5, false), song(6, false)], links: (Some("a1".into()), Some("al1".into())), ..FakeDoer::default() };

        assert_eq!(
            answer(&mut d, Request::Rate { item: s.clone(), rating: Rating::Love }),
            [Reply::Rating { song_id: "c1".into(), rating: Rating::Love }, msg("Added \"Song 001\" to Favourites", false)]
        );
        assert_eq!(
            answer(&mut d, Request::Rate { item: album.clone(), rating: Rating::Dislike }),
            [
                Reply::Outcome(Outcome::Rated { key: "900".into(), rating: Rating::Dislike }),
                msg("Apple Music will suggest less like \"Made Up Album\"", false)
            ]
        );
        assert_eq!(answer(&mut d, Request::AddToLibrary(album.clone())), [msg("Added \"Made Up Album\" to your library", true)]);
        assert_eq!(answer(&mut d, Request::DeleteFromLibrary(s.clone())), [msg("Deleted \"Song 001\" from your library", true)]);
        assert_eq!(
            answer(&mut d, Request::AddToPlaylist { playlist: list.clone(), item: album.clone(), songs: None }),
            [msg("Added 2 songs to \"Road Trip\"", true)]
        );
        assert_eq!(
            answer(&mut d, Request::AddToPlaylist { playlist: list.clone(), item: s.clone(), songs: Some(vec![song(1, true)]) }),
            [msg("Added \"Song 001\" to \"Road Trip\"", true)]
        );
        assert_eq!(
            answer(&mut d, Request::CreatePlaylist { name: "Late Night Drive".into(), item: s.clone(), songs: Some(vec![song(1, true)]) }),
            [msg("Created the playlist \"Late Night Drive\" with \"Song 001\"", true)]
        );
        assert_eq!(
            answer(&mut d, Request::Enqueue { item: album.clone(), next: false }),
            [Reply::Outcome(Outcome::Enqueue { songs: vec![song(5, false), song(6, false)], next: false }), msg("", false)]
        );
        assert_eq!(answer(&mut d, Request::GoToArtist(s.clone())), [Reply::Outcome(Outcome::Open("artist:a1".into())), msg("", false)]);
        assert_eq!(answer(&mut d, Request::GoToArtist(album.clone())), [Reply::Outcome(Outcome::Open("artist:a1".into())), msg("", false)]);
        assert_eq!(answer(&mut d, Request::GoToAlbum(song(1, true))), [Reply::Outcome(Outcome::Open("album:al1".into())), msg("", false)]);
        assert_eq!(answer(&mut d, Request::CreateStation(album.clone())), [msg("Apple Music has no station for \"Made Up Album\"", false)]);
        let station = Station { id: "ra.900".into(), name: "Made Up Station".into(), ..Station::default() };
        d.station = Some(station.clone());
        assert_eq!(answer(&mut d, Request::CreateStation(album.clone())), [Reply::Outcome(Outcome::Station(station)), msg("", false)]);
        d.credits = vec![Credit { role: "Producer".into(), names: vec!["Made Up Producer".into()] }];
        assert_eq!(
            answer(&mut d, Request::Credits(song(1, true))),
            [Reply::Outcome(Outcome::Credits { key: "c1".into(), credits: Ok(d.credits.clone()) }), msg("", false)]
        );
        assert_eq!(
            d.calls,
            [
                "rate Song 001 Love",
                "rate Made Up Album Dislike",
                "add Made Up Album",
                "delete Song 001",
                "tracks Made Up Album",
                "add_to_playlist p.1 2",
                "add_to_playlist p.1 1",
                "create_playlist Late Night Drive 1",
                "tracks Made Up Album",
                "song_links c1",
                "tracks Made Up Album",
                "song_links c5",
                "song_links c1",
                "station_for Made Up Album",
                "station_for Made Up Album",
                "credits c1",
            ]
        );

        // Failures say why, and change nothing.
        let mut d = FakeDoer { fail: Some("offline".into()), ..FakeDoer::default() };
        assert_eq!(
            answer(&mut d, Request::Rate { item: s.clone(), rating: Rating::Love }),
            [msg("Could not add \"Song 001\" to Favourites: offline", false)]
        );
        assert_eq!(answer(&mut d, Request::DeleteFromLibrary(s)), [msg("Could not delete \"Song 001\" from your library: offline", false)]);
        assert_eq!(
            answer(&mut d, Request::Ratings { kind: Rated::Song, ids: vec!["c1".into()] }),
            [Reply::Outcome(Outcome::RatingsFailed(vec!["c1".into()]))]
        );
    }

    #[test]
    fn ratings_are_answered_for_every_id_asked() {
        let mut d = FakeDoer { ratings: vec![("c1".into(), Rating::Love), ("c3".into(), Rating::Dislike)], ..FakeDoer::default() };
        let ids: Vec<String> = ["c1", "c2", "c3"].map(String::from).to_vec();
        assert_eq!(
            answer(&mut d, Request::Ratings { kind: Rated::Song, ids }),
            [
                Reply::Rating { song_id: "c1".into(), rating: Rating::Love },
                Reply::Rating { song_id: "c2".into(), rating: Rating::None },
                Reply::Rating { song_id: "c3".into(), rating: Rating::Dislike },
            ]
        );
        assert_eq!(d.calls, ["ratings Song c1,c2,c3"]);
    }

    #[test]
    fn ratings_are_read_in_batches_from_each_endpoint_and_a_404_means_none_rated() {
        // Synthetic answers, in the shape of Apple's ratings responses.
        let mut gets: Vec<(String, String)> = Vec::new();
        let mut get = |path: &str, ids: &str| -> anyhow::Result<serde_json::Value> {
            gets.push((path.to_string(), ids.to_string()));
            if path.ends_with("library-songs") {
                anyhow::bail!("GET {path}: HTTP 404: no ratings");
            }
            let data: Vec<serde_json::Value> = ids
                .split(',')
                .filter(|id| id.ends_with('0'))
                .map(|id| serde_json::json!({ "id": id, "type": "ratings", "attributes": { "value": if id == "c10" { -1 } else { 1 } } }))
                .collect();
            Ok(serde_json::json!({ "data": data }))
        };
        let mut ids: Vec<String> = (0..RATINGS_BATCH + 10).map(|i| format!("c{i}")).collect();
        ids.push("i.upload".into());
        let found = read_ratings(&mut get, Rated::Song, &ids).unwrap();
        assert_eq!(gets.len(), 3, "two catalogue batches and one library batch: {gets:?}");
        assert_eq!(gets[0].0, "/v1/me/ratings/songs");
        assert_eq!(gets[0].1.split(',').count(), RATINGS_BATCH);
        assert_eq!(gets[2], ("/v1/me/ratings/library-songs".to_string(), "i.upload".to_string()));
        assert!(found.contains(&("c0".into(), Rating::Love)) && found.contains(&("c10".into(), Rating::Dislike)));
        assert_eq!(found.len(), (0..RATINGS_BATCH + 10).filter(|i| i % 10 == 0).count());
        // Other failures are failures.
        let mut failing = |_: &str, _: &str| -> anyhow::Result<serde_json::Value> { anyhow::bail!("GET: HTTP 500: busy") };
        assert!(read_ratings(&mut failing, Rated::Song, &ids).is_err());
        assert_eq!(ratings_path(Rated::Album, "l.1"), "/v1/me/ratings/library-albums");
        assert_eq!(ratings_path(Rated::Album, "900"), "/v1/me/ratings/albums");
        assert_eq!(ratings_path(Rated::Playlist, "p.1"), "/v1/me/ratings/library-playlists");
        assert_eq!(ratings_path(Rated::Playlist, "pl.1"), "/v1/me/ratings/playlists");
        assert!(parse_ratings(&serde_json::json!({ "errors": [] })).is_empty());
    }

    #[test]
    fn copy_link_puts_each_kinds_link_on_the_clipboard() {
        let kinds = [
            Item::Song(song(1, true)),
            Item::Album(Album { catalog_id: Some("900".into()), name: "Made Up Album".into(), ..Album::default() }),
            Item::Playlist(Playlist { catalog_id: Some("pl.123".into()), name: "Made Up Mix".into(), ..Playlist::default() }),
            Item::Artist(Artist { catalog_id: Some("77".into()), name: "Made Up Band".into(), ..Artist::default() }),
            Item::Station(Station { id: "ra.77".into(), name: "Made Up Radio".into(), ..Station::default() }),
        ];
        for item in kinds {
            let mut d = FakeDoer::default();
            let replies = answer(&mut d, Request::CopyLink(item.clone()));
            let url = clipboard_text(&item, "us").unwrap_or_else(|| panic!("a link for {item:?}"));
            let (catalog, _) = ids(&item);
            assert!(url.starts_with("https://music.apple.com/us/"), "{url}");
            assert!(url.contains(catalog.unwrap()), "{url} names {catalog:?}");
            assert_eq!(d.copied, [url.clone()], "{item:?}");
            assert_eq!(replies, [msg(&format!("Link copied: {url}"), false)]);
        }
        // Without a catalogue id there is no link, and nothing is copied.
        let upload = Item::Song(Song { catalog_id: None, ..song(2, true) });
        assert_eq!(clipboard_text(&upload, "us"), None);
        let mut d = FakeDoer::default();
        assert_eq!(answer(&mut d, Request::CopyLink(upload)), [msg("\"Song 002\" has no link to copy", false)]);
        assert!(d.copied.is_empty());
        // What clip.exe reads: ASCII as is, anything else as UTF-16 with a byte order mark.
        assert_eq!(clip_bytes("https://music.apple.com/us/song/x/1"), b"https://music.apple.com/us/song/x/1");
        assert_eq!(clip_bytes("é"), [0xFF, 0xFE, 0xE9, 0x00]);
    }

    /// The next update in the inbox, waiting (a few seconds at most) for the worker thread.
    fn next_update(inbox: &crate::inbox::Inbox) -> Update {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(u) = inbox.try_recv() {
                return u;
            }
            assert!(Instant::now() < until, "the worker answers");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn favourite_artist_goes_to_the_worker_and_the_artists_rating_comes_back() {
        // SEARCH track: an artist on Apple Music is a Favourite or not (no Suggest Less).
        let band = Item::Artist(Artist { catalog_id: Some("77".into()), name: "Made Up Band".into(), ..Artist::default() });
        let mut d = FakeDoer::default();
        assert_eq!(
            answer(&mut d, Request::Rate { item: band.clone(), rating: Rating::Love }),
            [Reply::Outcome(Outcome::Rated { key: "77".into(), rating: Rating::Love }), msg("Added \"Made Up Band\" to Favourites", false)]
        );
        assert_eq!(
            answer(&mut d, Request::Rate { item: band.clone(), rating: Rating::None }),
            [Reply::Outcome(Outcome::Rated { key: "77".into(), rating: Rating::None }), msg("Removed \"Made Up Band\" from Favourites", false)]
        );
        assert_eq!(d.calls, ["rate Made Up Band Love", "rate Made Up Band None"]);
        assert_eq!(rated_kind(&band), Some(Rated::Artist));
        assert_eq!(rating_key(&band).as_deref(), Some("77"));
        assert_eq!(ratings_path(Rated::Artist, "77"), "/v1/me/ratings/artists");
        assert_eq!(rated_kind(&Item::Artist(Artist { name: "Library Only".into(), ..Artist::default() })), None);
    }

    #[test]
    fn the_worker_thread_sends_data_ahead_of_the_action_done_that_wakes_the_app() {
        let doer = FakeDoer { credits: vec![Credit { role: "Composer".into(), names: vec!["Made Up Composer".into()] }], ..FakeDoer::default() };
        let (n, inbox) = crate::inbox::inbox();
        let (requests, outcomes) = start_with(doer, n);
        requests.send(Request::Credits(song(1, false))).unwrap();
        assert!(matches!(next_update(&inbox), Update::ActionDone { ref message, library_changed: false } if message.is_empty()));
        assert!(matches!(outcomes.try_recv(), Ok(Outcome::Credits { ref key, credits: Ok(ref c) }) if key == "c1" && c.len() == 1));
        requests.send(Request::Ratings { kind: Rated::Song, ids: vec!["c1".into()] }).unwrap();
        assert!(matches!(next_update(&inbox), Update::SongRating { ref song_id, rating: Rating::None } if song_id == "c1"));
        requests.send(Request::AddToLibrary(Item::Song(song(1, false)))).unwrap();
        assert!(matches!(next_update(&inbox), Update::ActionDone { library_changed: true, .. }));
    }

    #[test]
    fn an_action_that_changed_the_library_syncs_it_again() {
        let (mut app, _sent, tx) = app_with(catalog());
        let syncs = Rc::new(RefCell::new(0));
        let s = syncs.clone();
        app.set_library_sync(move || *s.borrow_mut() += 1);
        answered(&mut app, &tx, Vec::new(), "Added \"Song 001\" to Favourites", false);
        assert_eq!(*syncs.borrow(), 0);
        assert_eq!(app.status(), Some("Added \"Song 001\" to Favourites"));
        answered(&mut app, &tx, Vec::new(), "Added \"Made Up Album\" to your library", true);
        assert_eq!(*syncs.borrow(), 1);
        assert_eq!(app.status(), Some("Added \"Made Up Album\" to your library"));
        // An empty message (data only) leaves the status line alone.
        answered(&mut app, &tx, Vec::new(), "", false);
        assert_eq!(app.status(), Some("Added \"Made Up Album\" to your library"));
    }

    #[test]
    fn the_menu_and_its_dialogs_draw_over_the_screen() {
        let (mut app, _sent, _tx) = app_with(catalog());
        key(&mut app, KeyCode::Char('.'));
        let text = screen(&app, 90, 30).join("\n");
        for word in ["Song 000", "Song · Artist 0", "Play Next", "Copy Link", "esc close"] {
            assert!(text.contains(word), "{word} in\n{text}");
        }
        // A screen too short for every choice scrolls the selection into view.
        key(&mut app, KeyCode::End);
        let text = screen(&app, 60, 12).join("\n");
        assert!(text.contains("Copy Link"), "{text}");
        // Tiny screens never panic.
        for (w, h) in [(24, 8), (30, 9), (1, 1), (0, 0)] {
            screen(&app, w, h);
        }
    }

    /// The largest plausible library: 50,000 songs, and a playlist of all of them. The menu acts
    /// on the row under the cursor at the far end of the list, asks for the ratings of the rows
    /// on screen only, and queues or adds the whole playlist.
    #[test]
    fn the_menu_works_on_a_fifty_thousand_song_library_and_asks_only_for_the_rows_on_screen() {
        const N: usize = 50_000;
        let all: Vec<usize> = (0..N).collect();
        let catalog = FakeCatalog::new((0..N).map(|i| song(i, true)).collect()).with_playlist(editable("Everything"), all);
        let (mut app, sent, _tx) = app_with(catalog);
        let last = app.catalog().all_songs()[N - 1].clone();
        let started = Instant::now();
        key(&mut app, KeyCode::End);
        key(&mut app, KeyCode::Char('.'));
        let Mode::Menu(m) = app.actions_mode() else { panic!("a menu") };
        assert_eq!(m.target.item, Item::Song(last), "the last row of the list");
        let asked: usize = sent.borrow().iter().map(|r| if let Request::Ratings { ids, .. } = r { ids.len() } else { 0 }).sum();
        assert!(asked <= 2 * (app.rows() + 2), "only the rows on screen: {asked}");
        key(&mut app, KeyCode::Esc);
        pick(&mut app, "Play Next");
        // The playlist itself: all of it plays last, and all of it goes into a new playlist.
        go(&mut app, View::Playlists);
        pick(&mut app, "Play Last");
        assert_eq!(app.queue().len(), 1 + N);
        pick(&mut app, "Add to Playlist");
        key(&mut app, KeyCode::Enter);
        typed(&mut app, "Copy");
        key(&mut app, KeyCode::Enter);
        let took = started.elapsed();
        let last = taken(&sent).pop();
        assert!(matches!(&last, Some(Request::CreatePlaylist { songs: Some(s), .. }) if s.len() == N), "{:?}", last.is_some());
        // A generous bound: the work is a copy of the list at most, and a slip into work per
        // song of the library on every key would take far longer.
        assert!(took < Duration::from_secs(2), "the menu on 50,000 songs took {took:?}");
    }
}
