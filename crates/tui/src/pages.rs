//! The web app's pages in the terminal (PARITY UI track): Home, New, Radio, Charts, artist and
//! album pages, the library's Recently Added, Made for You and Artists, the navigation stack Esc
//! walks back along, the sidebar's keys, and stations.
//!
//! A page is a [`PageView`]: Apple's [`Page`] (title, subtitle, notes, shelves) laid out as
//! blocks the cursor moves through: a link line ("Charts", "Open the Apple Music page"), a track
//! list (an album's, a playlist's, an artist's library songs, under the Play/Shuffle action
//! line), a horizontal shelf of item cards, or a vertical list (the library's artists). Up and
//! Down move between blocks (and along a list), Left and Right along a shelf, PageUp and PageDown
//! by a screen. [`PageView::place`] lays the blocks out; the app scrolls with it and the drawing
//! (crate::pages_ui) draws with it, so what the app keeps in view is what is on screen.
//!
//! Pages load off the UI thread: the app hands a [`BrowseRequest`] to its browse source (the
//! worker in crate::browse_worker) and the answer comes back through the inbox as
//! [`crate::inbox::Update::Page`]; meanwhile the page says "Loading...", and a failure says why
//! with "r to retry". The section pages (Home, New, Radio and the library's) are kept while the
//! user is elsewhere, so going back to one is instant; one older than [`PAGE_LIFE`] is asked for
//! again when shown and stays on screen until the fresh one comes. Pages opened on top
//! ([`App::open_page`]) form a stack: Esc goes back along it, a section key starts afresh.
//!
//! An algorithmic station plays as a stream of ordinary songs: the queue becomes its first
//! songs, and more are asked for while at most [`STATION_AHEAD`] are left, so playback never
//! stops; Autoplay stays out of its way meanwhile.
//!
//! This module is a child of crate::app (declared there), so its `impl App` block reaches the
//! app's private state the way app.rs itself does.

use super::{playable, App, Cursor, ListRef, Nav, PlayState, View, SEARCH_LIMIT};
use crate::catalog::Catalog;
use crate::engine::EngineLink;
use crate::sidebar::Entry;
use crossterm::event::KeyCode;
use prestissimo_apple::browse::{Item, Page, Shelf, Station};
use prestissimo_apple::{Album, Artist, Playlist, Song};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A page answer is reused for this long; a section page older than this is asked for again
/// when shown.
pub const PAGE_LIFE: Duration = Duration::from_secs(10 * 60);
/// Columns per item card on a shelf (the card's text and a two-column gap).
pub const CARD_W: usize = 24;
/// Rows of a shelf: its header, the cards' two lines, a blank row.
pub const SHELF_ROWS: usize = 4;
/// Most lines of a page's notes shown under its title.
pub const NOTES_LINES: usize = 3;
/// While a station plays, more of its songs are asked for once at most this many are left after
/// the current one.
pub const STATION_AHEAD: usize = 2;
/// Empty answers in a row after which a station stops asking.
pub const STATION_DRY_LIMIT: u8 = 3;
/// Pages kept on the navigation stack (the oldest goes first).
pub const MAX_STACK: usize = 32;
/// Most library albums an artist's library page lists.
const ARTIST_ALBUMS: usize = 200;

/// The page keys (see [`App::open_page`]).
pub const HOME: &str = "home";
pub const NEW: &str = "new";
pub const RADIO: &str = "radio";
pub const CHARTS: &str = "charts";
pub const RECENTLY_ADDED: &str = "library:recently-added";
pub const ARTISTS: &str = "library:artists";
pub const MADE_FOR_YOU: &str = "library:made-for-you";

/// The title of the shelf an album's or a catalogue playlist's page carries its track list in
/// (always its first shelf: the browse worker puts it there, and the page takes it out as the
/// track list).
pub const TRACKS: &str = "Tracks";

/// Said where a page or station needs Apple Music and no browse source is hooked up.
pub const NOT_CONNECTED: &str = "Apple Music is not connected";
/// Said for a live station (a broadcast, not a stream of songs).
pub const LIVE_RADIO: &str = "Live radio stations cannot be played yet";
/// How the browse worker's status line message starts when a station's songs could not be
/// fetched ("Station: offline"); the app puts the station's name in its place when the (empty)
/// answer follows.
pub const STATION_FAILED: &str = "Station: ";

/// What the app asks its browse source for (answered through the inbox).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowseRequest {
    /// A page by its key: answered with [`crate::inbox::Update::Page`].
    Page(String),
    /// More songs of an algorithmic station: answered with
    /// [`crate::inbox::Update::StationTracks`] (empty when there are none or it failed).
    StationTracks(String),
    /// The library changed: pages remembered under keys starting with this ([`LIBRARY`]) are
    /// forgotten, so the next ask for one fetches it afresh. Not answered.
    Forget(String),
}

/// How the keys of the library's pages start (Recently Added, Artists, Made for You).
pub const LIBRARY: &str = "library:";

/// The section page a view shows (its key); None for search, the library lists and the queue.
pub fn root_key(view: View) -> Option<&'static str> {
    match view {
        View::Home => Some(HOME),
        View::New => Some(NEW),
        View::Radio => Some(RADIO),
        View::RecentlyAdded => Some(RECENTLY_ADDED),
        View::MadeForYou => Some(MADE_FOR_YOU),
        View::Artists => Some(ARTISTS),
        View::Search | View::Songs | View::Albums | View::Playlists | View::Queue => None,
    }
}

/// Pages whose first shelf is their track list (the browse worker puts it there).
fn tracks_first(key: &str) -> bool {
    key.starts_with("album:") || key.starts_with("playlist:")
}

/// Where a page's answer stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Load {
    Loading,
    /// A short reason ("offline").
    Failed(String),
    Ready,
}

/// One thing the cursor rests on in a page, top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// The page's link line: Enter opens [`PageView::link`].
    Link,
    /// The page's track list ([`PageView::tracks`]), under the Play/Shuffle action line.
    Tracks,
    /// A shelf of item cards: an index into the page's shelves.
    Shelf(usize),
    /// A shelf shown as a vertical list (the library's artists).
    List(usize),
}

/// Where a shelf's cursor is: the selected item and the first visible one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShelfPos {
    pub item: usize,
    pub left: usize,
}

/// Where a block sits in a page's body: its first row (from the top of the body) and its rows.
/// `clipped` when it does not fit (the page scrolls before it is selected).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub block: usize,
    pub y: usize,
    pub h: usize,
    pub clipped: bool,
}

/// Cards that fit on a shelf `width` columns wide (a two-column margin each side, for the
/// scroll marks).
pub fn cards_fit(width: usize) -> usize {
    (width.saturating_sub(4) / CARD_W).max(1)
}

/// The first visible card of a shelf of `n` items so that `pos.item` is among `cards` shown.
pub fn shelf_left(pos: ShelfPos, n: usize, cards: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let item = pos.item.min(n - 1);
    let cards = cards.max(1);
    let mut left = pos.left;
    if item < left {
        left = item;
    } else if item >= left + cards {
        left = item + 1 - cards;
    }
    left.min(n.saturating_sub(cards))
}

/// `text` as lines of at most `width` characters, words kept whole where they fit (a longer one
/// is cut), at most `max` lines: the last ends with an ellipsis when there was more. Line breaks
/// start new lines; other control characters separate words. Reads only as far as it needs.
pub fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    if max == 0 {
        return lines;
    }
    'paras: for para in text.split('\n') {
        let mut line = String::new();
        let mut n = 0usize;
        for word in para.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()) {
            let mut rest = word;
            while !rest.is_empty() {
                // A word wider than a line goes in line-wide pieces.
                let end = rest.char_indices().nth(width).map_or(rest.len(), |(i, _)| i);
                let (piece, tail) = rest.split_at(end);
                rest = tail;
                let w = piece.chars().count();
                if n > 0 && n + 1 + w > width {
                    lines.push(std::mem::take(&mut line));
                    n = 0;
                    if lines.len() > max {
                        break 'paras;
                    }
                }
                if n > 0 {
                    line.push(' ');
                    n += 1;
                }
                line.push_str(piece);
                n += w;
            }
        }
        if n > 0 {
            lines.push(line);
        }
        if lines.len() > max {
            break;
        }
    }
    if lines.len() > max {
        lines.truncate(max);
        if let Some(last) = lines.last_mut() {
            while last.chars().count() + 1 > width {
                last.pop();
            }
            while last.ends_with(' ') {
                last.pop();
            }
            last.push('…');
        }
    }
    lines
}

/// One line of plain text: control characters become spaces, ends trimmed, at most `max` chars.
pub fn one_line(text: &str, max: usize) -> String {
    let s: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(max).collect();
    s.trim().to_string()
}

/// "Artist · 1999" (or whichever of the two an album has).
pub fn album_line(album: &Album) -> String {
    match (album.artist.trim(), album.year) {
        ("", None) => String::new(),
        ("", Some(y)) => y.to_string(),
        (a, None) => a.to_string(),
        (a, Some(y)) => format!("{a} · {y}"),
    }
}

/// "1 song", "12 albums".
fn count(n: usize, unit: &str) -> String {
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

/// How names compare for "the same artist": trimmed, case folded.
fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}

/// A page on screen: what Apple sent (or the library gave), how it is laid out, and where the
/// cursor is in it.
#[derive(Debug)]
pub struct PageView {
    pub key: String,
    /// What the breadcrumb calls it until the page has a title (the name of the item it was
    /// opened from, or the section's name).
    pub label: String,
    /// The subtitle to show when the page has none (a playlist's curator, say).
    pub hint: String,
    pub page: Page,
    pub load: Load,
    /// A fresh copy was asked for; the page on screen stays until it comes.
    pub refreshing: bool,
    /// It was handed to the browse source (false while none was hooked up).
    pub(crate) requested: bool,
    /// When its answer came.
    pub(crate) loaded_at: Option<Instant>,
    /// The link line: what it says and the page it opens.
    pub link: Option<(String, String)>,
    /// The track list (an album's or a playlist's tracks, an artist's library songs), shared
    /// with the queue when played.
    pub tracks: Vec<Arc<Song>>,
    pub tracks_cursor: Cursor,
    /// The cursor of the page's vertical list (the library's artists).
    pub list_cursor: Cursor,
    pub blocks: Vec<Block>,
    /// The selected block.
    pub sel: usize,
    /// The first block shown (the title's subtitle and notes show only while it is 0).
    pub top: usize,
    /// Per shelf of the page.
    pub shelf_pos: Vec<ShelfPos>,
    /// Built here from the library: shown at once, never asked of Apple Music.
    pub local: bool,
}

impl PageView {
    /// A page Apple Music answers for (asked for by the app); "Loading..." until then.
    pub fn remote(key: &str, label: &str) -> Self {
        // New leads to the charts, as the web app's New does.
        let link = (key == NEW).then(|| ("Charts: top songs, albums and playlists".to_string(), CHARTS.to_string()));
        PageView {
            key: key.to_string(),
            label: label.to_string(),
            hint: String::new(),
            page: Page::default(),
            load: Load::Loading,
            refreshing: false,
            requested: false,
            loaded_at: None,
            link,
            tracks: Vec::new(),
            tracks_cursor: Cursor::default(),
            list_cursor: Cursor::default(),
            blocks: Vec::new(),
            sel: 0,
            top: 0,
            shelf_pos: Vec::new(),
            local: false,
        }
    }

    /// A page built here from the library: the link line first, then the shelves, then the
    /// track list.
    pub fn local(key: String, page: Page, tracks: Vec<Song>, link: Option<(String, String)>) -> Self {
        let mut p = PageView::remote(&key, &page.title);
        p.local = true;
        p.load = Load::Ready;
        p.page = page;
        p.tracks = tracks.into_iter().map(Arc::new).collect();
        p.link = link;
        if p.link.is_some() {
            p.blocks.push(Block::Link);
        }
        for (i, s) in p.page.shelves.iter().enumerate() {
            if !s.items.is_empty() {
                p.blocks.push(Block::Shelf(i));
            }
        }
        if !p.tracks.is_empty() {
            p.blocks.push(Block::Tracks);
        }
        p.shelf_pos = vec![ShelfPos::default(); p.page.shelves.len()];
        p
    }

    /// The page's title, else its label.
    pub fn title(&self) -> &str {
        if !self.page.title.trim().is_empty() {
            &self.page.title
        } else {
            &self.label
        }
    }

    /// An answer for it is wanted (it is loading, or a fresh copy was asked for).
    pub fn waiting(&self) -> bool {
        self.load == Load::Loading || self.refreshing
    }

    /// Apple's answer arrived: its blocks are laid out. A refresh keeps the cursor where it was
    /// (the app fits it to the new page); a first answer starts at the top.
    pub fn apply(&mut self, mut page: Page, now: Instant) {
        let refresh = self.load == Load::Ready;
        self.tracks = if tracks_first(&self.key) && !page.shelves.is_empty() {
            page.shelves
                .remove(0)
                .items
                .into_iter()
                .filter_map(|i| match i {
                    Item::Song(s) => Some(Arc::new(s)),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        if page.subtitle.trim().is_empty() {
            page.subtitle = self.hint.clone();
        }
        self.page = page;
        self.load = Load::Ready;
        self.refreshing = false;
        self.loaded_at = Some(now);
        let mut blocks = Vec::new();
        if self.link.is_some() {
            blocks.push(Block::Link);
        }
        if !self.tracks.is_empty() {
            blocks.push(Block::Tracks);
        }
        let list = self.key == ARTISTS;
        for (i, s) in self.page.shelves.iter().enumerate() {
            if !s.items.is_empty() {
                blocks.push(if list { Block::List(i) } else { Block::Shelf(i) });
            }
        }
        self.blocks = blocks;
        self.shelf_pos.resize(self.page.shelves.len(), ShelfPos::default());
        if !refresh {
            self.sel = 0;
            self.top = 0;
            self.tracks_cursor = Cursor::default();
            self.list_cursor = Cursor::default();
            self.shelf_pos.iter_mut().for_each(|p| *p = ShelfPos::default());
        }
    }

    /// The page could not be loaded: it says why (a page already on screen stays instead).
    pub fn fail(&mut self, message: &str) {
        if self.refreshing {
            self.refreshing = false;
            return;
        }
        let why = one_line(message, 80);
        self.load = Load::Failed(if why.is_empty() { "Apple Music did not answer".into() } else { why });
    }

    pub fn block(&self) -> Option<Block> {
        self.blocks.get(self.sel).copied()
    }

    /// The selected shelf (an index into the page's shelves), when a shelf is selected.
    pub fn selected_shelf(&self) -> Option<usize> {
        match self.block()? {
            Block::Shelf(s) => Some(s),
            _ => None,
        }
    }

    /// The selected item's index in the selected shelf.
    pub fn selected_item_index(&self) -> Option<usize> {
        let s = self.selected_shelf()?;
        Some(self.shelf_pos.get(s)?.item)
    }

    fn items_len(&self, s: usize) -> usize {
        self.page.shelves.get(s).map_or(0, |sh| sh.items.len())
    }

    /// The selected item: on a shelf, or in the list.
    pub fn item(&self) -> Option<&Item> {
        match self.block()? {
            Block::Shelf(s) => self.page.shelves.get(s)?.items.get(self.shelf_pos.get(s)?.item),
            Block::List(s) => self.page.shelves.get(s)?.items.get(self.list_cursor.selected),
            _ => None,
        }
    }

    /// The song under the cursor: a track, or a song on a shelf.
    pub fn song(&self) -> Option<&Song> {
        match self.block()? {
            Block::Tracks => self.tracks.get(self.tracks_cursor.selected).map(|s| &**s),
            _ => match self.item()? {
                Item::Song(s) => Some(s),
                _ => None,
            },
        }
    }

    /// Item `i` of the selected shelf, when it is a song.
    pub fn shelf_song(&self, i: usize) -> Option<&Song> {
        match self.page.shelves.get(self.selected_shelf()?)?.items.get(i)? {
            Item::Song(s) => Some(s),
            _ => None,
        }
    }

    /// The playable songs of the selected shelf from item `i` on.
    pub fn shelf_songs_from(&self, i: usize) -> Vec<Arc<Song>> {
        let Some(shelf) = self.selected_shelf().and_then(|s| self.page.shelves.get(s)) else { return Vec::new() };
        shelf
            .items
            .get(i..)
            .unwrap_or_default()
            .iter()
            .filter_map(|it| match it {
                Item::Song(s) if playable(s) => Some(Arc::new(s.clone())),
                _ => None,
            })
            .collect()
    }

    /// It has a track list to play (`P`, `S` and the action line).
    pub fn has_tracks(&self) -> bool {
        self.load == Load::Ready && self.blocks.contains(&Block::Tracks)
    }

    // ---- moving ----

    /// Entering a block from above: a list starts at its first row.
    fn enter_from_above(&mut self) {
        match self.block() {
            Some(Block::Tracks) => self.tracks_cursor.selected = 0,
            Some(Block::List(_)) => self.list_cursor.selected = 0,
            _ => {}
        }
    }

    /// Entering a block from below: a list starts at its last row.
    fn enter_from_below(&mut self) {
        match self.block() {
            Some(Block::Tracks) => self.tracks_cursor.selected = self.tracks.len().saturating_sub(1),
            Some(Block::List(s)) => self.list_cursor.selected = self.items_len(s).saturating_sub(1),
            _ => {}
        }
    }

    pub fn up(&mut self) {
        match self.block() {
            Some(Block::Tracks) if self.tracks_cursor.selected > 0 => self.tracks_cursor.selected -= 1,
            Some(Block::List(_)) if self.list_cursor.selected > 0 => self.list_cursor.selected -= 1,
            _ if self.sel > 0 => {
                self.sel -= 1;
                self.enter_from_below();
            }
            _ => {}
        }
    }

    pub fn down(&mut self) {
        match self.block() {
            Some(Block::Tracks) if self.tracks_cursor.selected + 1 < self.tracks.len() => self.tracks_cursor.selected += 1,
            Some(Block::List(s)) if self.list_cursor.selected + 1 < self.items_len(s) => self.list_cursor.selected += 1,
            _ if self.sel + 1 < self.blocks.len() => {
                self.sel += 1;
                self.enter_from_above();
            }
            _ => {}
        }
    }

    /// Left along the selected shelf; false when no shelf is selected (the key is not ours).
    pub fn left(&mut self) -> bool {
        let Some(s) = self.selected_shelf() else { return false };
        if let Some(p) = self.shelf_pos.get_mut(s) {
            p.item = p.item.saturating_sub(1);
        }
        true
    }

    /// Right along the selected shelf; false when no shelf is selected.
    pub fn right(&mut self) -> bool {
        let Some(s) = self.selected_shelf() else { return false };
        let n = self.items_len(s);
        if let Some(p) = self.shelf_pos.get_mut(s) {
            p.item = (p.item + 1).min(n.saturating_sub(1));
        }
        true
    }

    /// Blocks a screen moves past (PageUp, PageDown) between shelves.
    fn blocks_per_screen(body_h: usize) -> usize {
        (body_h / SHELF_ROWS).max(1)
    }

    /// The rows the selected list (tracks or the vertical list) shows its items in.
    fn shown_rows(&self, body_h: usize, width: usize) -> usize {
        let head = match self.block() {
            Some(Block::Tracks) => 2,
            _ => 1,
        };
        self.place(self.top, body_h, width).iter().find(|p| p.block == self.sel).map_or(body_h, |p| p.h).saturating_sub(head).max(1)
    }

    /// PageDown: a screen further along a list, then on past it; between shelves, a screen of
    /// shelves.
    pub fn page_down(&mut self, body_h: usize, width: usize) {
        let rows = self.shown_rows(body_h, width);
        match self.block() {
            None => {}
            Some(Block::Tracks) if self.tracks_cursor.selected + 1 < self.tracks.len() => {
                self.tracks_cursor.step(Nav::PageDown, self.tracks.len(), rows)
            }
            Some(Block::List(s)) if self.list_cursor.selected + 1 < self.items_len(s) => {
                let n = self.items_len(s);
                self.list_cursor.step(Nav::PageDown, n, rows)
            }
            Some(_) => {
                let to = (self.sel + Self::blocks_per_screen(body_h)).min(self.blocks.len() - 1);
                if to != self.sel {
                    self.sel = to;
                    self.enter_from_above();
                }
            }
        }
    }

    /// PageUp: the other way.
    pub fn page_up(&mut self, body_h: usize, width: usize) {
        let rows = self.shown_rows(body_h, width);
        match self.block() {
            None => {}
            Some(Block::Tracks) if self.tracks_cursor.selected > 0 => self.tracks_cursor.step(Nav::PageUp, self.tracks.len(), rows),
            Some(Block::List(s)) if self.list_cursor.selected > 0 => {
                let n = self.items_len(s);
                self.list_cursor.step(Nav::PageUp, n, rows)
            }
            Some(_) => {
                let to = self.sel.saturating_sub(Self::blocks_per_screen(body_h));
                if to != self.sel {
                    self.sel = to;
                    self.enter_from_below();
                }
            }
        }
    }

    /// The first block (the top of its list).
    pub fn first(&mut self) {
        self.sel = 0;
        self.top = 0;
        self.enter_from_above();
    }

    /// The last block (the end of its list).
    pub fn last(&mut self) {
        self.sel = self.blocks.len().saturating_sub(1);
        self.enter_from_below();
    }

    // ---- layout ----

    /// The lines under the title: the subtitle (if any) and the notes, wrapped to `width`.
    pub fn header_lines(&self, width: usize) -> (Option<String>, Vec<String>) {
        let sub = one_line(&self.page.subtitle, 200);
        let notes = wrap(&self.page.notes, width.saturating_sub(4), NOTES_LINES);
        ((!sub.is_empty()).then_some(sub), notes)
    }

    /// Rows the lines under the title take (with a blank row after them), shown while the page
    /// is scrolled to its top.
    pub fn header_h(&self, width: usize) -> usize {
        let (sub, notes) = self.header_lines(width);
        let n = sub.is_some() as usize + notes.len();
        if n > 0 {
            n + 1
        } else {
            0
        }
    }

    /// Rows block `b` takes with room enough.
    fn natural_h(&self, b: usize) -> usize {
        match self.blocks[b] {
            Block::Link => 2,
            Block::Shelf(_) => SHELF_ROWS,
            Block::Tracks => 2 + self.tracks.len().max(1),
            Block::List(s) => 1 + self.items_len(s).max(1),
        }
    }

    /// The blocks shown from `top` in a body `body_h` rows high: lists take the room left (they
    /// scroll inside), a shelf or link that does not fit is clipped (unless it is the first
    /// shown: nothing more fits then).
    pub fn place(&self, top: usize, body_h: usize, width: usize) -> Vec<Placed> {
        let mut out = Vec::new();
        let mut y = if top == 0 { self.header_h(width) } else { 0 };
        for b in top..self.blocks.len() {
            if y >= body_h {
                break;
            }
            let room = body_h - y;
            let natural = self.natural_h(b);
            let need = match self.blocks[b] {
                Block::Tracks => natural.min(3),
                Block::List(_) => natural.min(2),
                _ => natural,
            };
            let h = natural.min(room);
            out.push(Placed { block: b, y, h, clipped: room < need && y > 0 });
            y += h;
        }
        out
    }

    /// Keeps everything in range and the selection in view, for a body `body_h` rows high and
    /// `width` columns wide.
    pub fn fit(&mut self, body_h: usize, width: usize) {
        let cards = cards_fit(width);
        self.shelf_pos.resize(self.page.shelves.len(), ShelfPos::default());
        for (s, pos) in self.shelf_pos.iter_mut().enumerate() {
            let n = self.page.shelves[s].items.len();
            if n == 0 {
                *pos = ShelfPos::default();
                continue;
            }
            pos.item = pos.item.min(n - 1);
            pos.left = shelf_left(*pos, n, cards);
        }
        if self.blocks.is_empty() {
            self.sel = 0;
            self.top = 0;
            return;
        }
        self.sel = self.sel.min(self.blocks.len() - 1);
        self.top = self.top.min(self.sel);
        while self.top < self.sel {
            let placed = self.place(self.top, body_h, width);
            if placed.iter().any(|p| p.block == self.sel && !p.clipped) {
                break;
            }
            self.top += 1;
        }
        let tracks = self.tracks.len();
        let list = self.blocks.iter().find_map(|b| match b {
            Block::List(s) => Some(self.items_len(*s)),
            _ => None,
        });
        let mut tracks_rows = body_h.saturating_sub(2).max(1);
        let mut list_rows = body_h.saturating_sub(1).max(1);
        for p in self.place(self.top, body_h, width) {
            match self.blocks[p.block] {
                Block::Tracks => tracks_rows = p.h.saturating_sub(2).max(1),
                Block::List(_) => list_rows = p.h.saturating_sub(1).max(1),
                _ => {}
            }
        }
        self.tracks_cursor.fit(tracks, tracks_rows);
        if let Some(n) = list {
            self.list_cursor.fit(n, list_rows);
        }
    }
}

/// An algorithmic station being played.
#[derive(Debug)]
pub struct StationPlay {
    pub station: Station,
    /// Its first songs came and play.
    pub started: bool,
    /// Songs were asked for and have not come yet.
    pub pending: bool,
    /// The queue position when they were last asked for: not asked again on the same song (an
    /// empty answer is not a reason to ask at once again).
    asked_at: Option<usize>,
    /// The queue ran out while they were on their way: they start playback when they come.
    resume: bool,
    /// Empty answers in a row.
    dry: u8,
}

/// Every page the app holds, and the station playing.
#[derive(Debug)]
pub struct Pages {
    /// The section pages (Home, New, Radio, Recently Added, Made for You, Artists), kept while
    /// the user is elsewhere.
    pub roots: Vec<PageView>,
    /// Pages opened on top of the view, the newest last: Esc goes back along it.
    pub stack: Vec<PageView>,
    /// The algorithmic station playing, if one is.
    pub station: Option<StationPlay>,
    /// How long a section page is shown before it is asked for again ([`PAGE_LIFE`]).
    pub life: Duration,
}

impl Default for Pages {
    fn default() -> Self {
        Pages { roots: Vec::new(), stack: Vec::new(), station: None, life: PAGE_LIFE }
    }
}

type BrowseSource = Option<Box<dyn FnMut(BrowseRequest)>>;

/// Asks `browse` for page `p`: Loading until it comes (a refresh keeps the page on screen).
/// Without a source it says Apple Music is not connected.
fn ask_page(browse: &mut BrowseSource, p: &mut PageView) {
    match browse.as_mut() {
        Some(ask) => {
            ask(BrowseRequest::Page(p.key.clone()));
            p.requested = true;
            if !p.refreshing {
                p.load = Load::Loading;
            }
        }
        None => {
            p.requested = false;
            p.refreshing = false;
            if p.load != Load::Ready {
                p.load = Load::Failed(NOT_CONNECTED.into());
            }
        }
    }
}

impl<C: Catalog, E: EngineLink> App<C, E> {
    /// Where pages and station songs are asked for: they are fetched elsewhere (off this
    /// thread) and come back as [`crate::inbox::Update::Page`] and
    /// [`crate::inbox::Update::StationTracks`]. Without it the pages say Apple Music is not
    /// connected. Pages shown before it was hooked up (the start page) are asked for now.
    pub fn set_browse_source(&mut self, ask: impl FnMut(BrowseRequest) + 'static) {
        self.browse = Some(Box::new(ask));
        let mut asked: Vec<String> = Vec::new();
        let browse = &mut self.browse;
        for p in self.pages.roots.iter_mut().chain(self.pages.stack.iter_mut()) {
            if p.local || p.requested || p.load == Load::Ready {
                continue;
            }
            if asked.contains(&p.key) {
                p.requested = true;
                p.load = Load::Loading;
                continue;
            }
            ask_page(browse, p);
            asked.push(p.key.clone());
        }
        self.dirty = true;
    }

    /// The page on screen: the newest one opened on top, else the view's section page.
    pub fn shown_page(&self) -> Option<&PageView> {
        if let Some(p) = self.pages.stack.last() {
            return Some(p);
        }
        let key = root_key(self.view)?;
        self.pages.roots.iter().find(|p| p.key == key)
    }

    pub(crate) fn shown_page_mut(&mut self) -> Option<&mut PageView> {
        let key = root_key(self.view);
        match self.pages.stack.last_mut() {
            Some(p) => Some(p),
            None => key.and_then(|k| self.pages.roots.iter_mut().find(|p| p.key == k)),
        }
    }

    /// The page on screen and the browse source (to ask about it).
    fn shown_with_source(&mut self) -> (Option<&mut PageView>, &mut BrowseSource) {
        let key = root_key(self.view);
        let page = match self.pages.stack.last_mut() {
            Some(p) => Some(p),
            None => key.and_then(|k| self.pages.roots.iter_mut().find(|p| p.key == k)),
        };
        (page, &mut self.browse)
    }

    /// The algorithmic station playing (its first songs came), for the now-playing bar.
    pub fn station_name(&self) -> Option<&str> {
        self.pages.station.as_ref().filter(|s| s.started).map(|s| s.station.name.as_str())
    }

    /// A shelf is selected on the page shown (Left and Right move along it then).
    pub fn page_on_shelf(&self) -> bool {
        !self.sidebar.focused && self.shown_page().is_some_and(|p| p.selected_shelf().is_some())
    }

    /// The item selected on the page shown (for the actions menu, say).
    pub fn page_item(&self) -> Option<&Item> {
        self.shown_page()?.item()
    }

    /// Whether the sidebar is on screen: turned on (b) and the terminal wide enough.
    pub fn sidebar_shown(&self) -> bool {
        self.sidebar.shown_at(self.width)
    }

    /// Rows of the sidebar: from the title row to the last list row.
    pub(crate) fn sidebar_rows(&self) -> usize {
        self.rows + 2
    }

    /// Columns pages get: the terminal less the sidebar, and less the lyrics pane beside them.
    pub(crate) fn page_width(&self) -> usize {
        let mut w = self.width;
        if self.sidebar_shown() {
            w = w.saturating_sub(crate::sidebar::WIDTH);
        }
        if self.show_lyrics && w >= 70 {
            w -= w * 2 / 5;
        }
        w as usize
    }

    /// Rows of a page's body: the list rows and the headings row above them.
    pub(crate) fn page_rows(&self) -> usize {
        self.rows + 1
    }

    pub(crate) fn fit_shown_page(&mut self) {
        let (h, w) = (self.page_rows(), self.page_width());
        if let Some(p) = self.shown_page_mut() {
            p.fit(h, w);
        }
    }

    /// After a resize (or the sidebar coming or going): every page and the sidebar fit again.
    pub(crate) fn fit_pages(&mut self) {
        if !self.sidebar_shown() {
            self.sidebar.focused = false;
        }
        let (h, w) = (self.page_rows(), self.page_width());
        for p in self.pages.roots.iter_mut().chain(self.pages.stack.iter_mut()) {
            p.fit(h, w);
        }
        let rows = self.sidebar_rows();
        self.sidebar.fit(rows);
    }

    /// The library's playlists, for the sidebar (again after a sync). A failure leaves them as
    /// they were: the Playlists view says what went wrong.
    pub(crate) fn reload_sidebar_playlists(&mut self) {
        if let Ok(p) = self.catalog.playlists() {
            self.sidebar.playlists = p;
        }
        let rows = self.sidebar_rows();
        self.sidebar.fit(rows);
    }

    /// The sidebar row of where the user is: the playlist open in the Playlists view when it is
    /// one of the sidebar's, else the view.
    pub fn sidebar_current(&self) -> usize {
        if self.view == View::Playlists {
            if let Some(o) = &self.playlists.open {
                if let Some(i) = self.sidebar.playlists.iter().position(|p| same_playlist(p, &o.item)) {
                    return self.sidebar.playlist_row(i);
                }
            }
        }
        self.sidebar.row_of(self.view)
    }

    // ---- going places ----

    /// A section from a digit, Alt+digit or the sidebar: from its top (pages opened on top close).
    pub(crate) fn go_to(&mut self, view: View) {
        self.pages.stack.clear();
        self.switch_view(view);
    }

    /// The pages' and the sidebar's part of switching to `view` (switch_view calls it): a section
    /// page is asked for when missing, failed or older than [`Pages::life`]; a stale one stays
    /// on screen until the fresh one comes.
    pub(crate) fn show_root(&mut self, view: View) {
        let current = self.sidebar_current();
        let rows = self.sidebar_rows();
        if !self.sidebar.focused || !matches!(self.sidebar.entry(self.sidebar.cursor.selected), Some(Entry::Playlist(_))) {
            self.sidebar.point_at(current, rows);
        }
        let Some(key) = root_key(view) else { return };
        let now = Instant::now();
        let life = self.pages.life;
        let browse = &mut self.browse;
        match self.pages.roots.iter_mut().find(|p| p.key == key) {
            Some(p) => {
                let stale = p.load == Load::Ready && !p.refreshing && p.loaded_at.is_none_or(|t| now.saturating_duration_since(t) >= life);
                let failed = matches!(p.load, Load::Failed(_)) && browse.is_some();
                if stale {
                    p.refreshing = true;
                    ask_page(browse, p);
                } else if failed {
                    ask_page(browse, p);
                }
            }
            None => {
                let mut p = PageView::remote(key, view.title());
                ask_page(browse, &mut p);
                self.pages.roots.push(p);
            }
        }
        self.fit_shown_page();
    }

    /// [`App::open_page`] with a label for the breadcrumb until the page comes.
    pub(crate) fn open_page_labelled(&mut self, key: &str, label: &str) {
        self.open_page_hinted(key, label, String::new());
    }

    fn open_page_hinted(&mut self, key: &str, label: &str, hint: String) {
        let mut p = PageView::remote(key.trim(), label);
        p.hint = hint;
        ask_page(&mut self.browse, &mut p);
        self.push_page(p);
    }

    /// Shows `p` on top of what is shown; Esc comes back.
    pub(crate) fn push_page(&mut self, p: PageView) {
        self.search.focused = false;
        self.sidebar.focused = false;
        if self.pages.stack.len() >= MAX_STACK {
            self.pages.stack.remove(0);
        }
        self.pages.stack.push(p);
        self.fit_shown_page();
        self.dirty = true;
    }

    /// Back from a page opened on top; false when none is.
    fn pop_page(&mut self) -> bool {
        let popped = self.pages.stack.pop().is_some();
        if popped {
            self.fit_shown_page();
            self.dirty = true;
        }
        popped
    }

    /// A page's answer arrived (see [`crate::inbox::Update::Page`]): every page waiting for that
    /// key takes it. An answer nobody waits for (the user went back from that page, or it came
    /// twice) changes nothing.
    pub(crate) fn page_arrived(&mut self, key: String, page: Result<Page, String>) {
        let now = Instant::now();
        let mut hit = false;
        for p in self.pages.roots.iter_mut().chain(self.pages.stack.iter_mut()) {
            if p.local || p.key != key || !p.waiting() {
                continue;
            }
            hit = true;
            match &page {
                Ok(page) => p.apply(page.clone(), now),
                Err(why) => p.fail(why),
            }
        }
        if !hit {
            return;
        }
        self.fit_pages();
        self.dirty = true;
        if self.prefetch_highlight {
            self.update_prefetch();
        }
    }

    /// An action changed the library (added or deleted something, edited a playlist): the
    /// library's section pages (Recently Added, Artists, Made for You) are out of date. The
    /// browse worker forgets its copies, and each page is asked for afresh when next shown; the
    /// one on screen at once (it stays there until the fresh one comes).
    pub(crate) fn library_pages_changed(&mut self) {
        let library = |p: &PageView| !p.local && p.key.starts_with(LIBRARY);
        if !self.pages.roots.iter().any(library) {
            return;
        }
        // Forgotten first: the worker serves requests in order.
        if let Some(ask) = self.browse.as_mut() {
            ask(BrowseRequest::Forget(LIBRARY.into()));
        }
        let shown = if self.pages.stack.is_empty() { root_key(self.view) } else { None };
        let browse = &mut self.browse;
        for p in self.pages.roots.iter_mut().filter(|p| library(&**p)) {
            p.loaded_at = None;
            if shown == Some(p.key.as_str()) && p.load == Load::Ready && !p.refreshing {
                p.refreshing = true;
                ask_page(browse, p);
            }
        }
        self.dirty = true;
    }

    /// `r` on a page that could not be loaded: asked for again.
    fn retry_page(&mut self) {
        let (page, browse) = self.shown_with_source();
        if let Some(p) = page {
            p.refreshing = false;
            ask_page(browse, p);
        }
        self.dirty = true;
    }

    // ---- keys ----

    /// Keys for the sidebar and pages, before the views' own bindings; true when the key was
    /// theirs. `b` toggles the sidebar, Tab moves between it and the content; while it has the
    /// focus its keys move in it; on a page, the page's.
    pub(crate) fn browse_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Char('b') => {
                self.toggle_sidebar();
                return true;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.toggle_sidebar_focus();
                return true;
            }
            _ => {}
        }
        if self.sidebar.focused {
            if self.sidebar_shown() {
                // Its keys; the rest are the global ones (Space, n, p...), never the page's.
                return self.sidebar_key(code);
            }
            self.sidebar.focused = false;
        }
        if self.shown_page().is_none() {
            return false;
        }
        self.page_key(code)
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar.on = !self.sidebar.on;
        if !self.sidebar.on {
            self.sidebar.focused = false;
        }
        self.status = Some(match (self.sidebar.on, self.sidebar_shown()) {
            (false, _) => "Sidebar off: b shows it again".to_string(),
            (true, true) => "Sidebar on: Tab moves between it and the list".to_string(),
            (true, false) => format!("Sidebar on: it shows in a window at least {} columns wide", crate::sidebar::MIN_WIDTH),
        });
        self.fit_pages();
        self.dirty = true;
    }

    fn toggle_sidebar_focus(&mut self) {
        if !self.sidebar_shown() {
            self.sidebar.focused = false;
            return;
        }
        self.sidebar.focused = !self.sidebar.focused;
        if self.sidebar.focused {
            self.search.focused = false;
            let (current, rows) = (self.sidebar_current(), self.sidebar_rows());
            self.sidebar.point_at(current, rows);
        }
        self.dirty = true;
    }

    fn sidebar_key(&mut self, code: KeyCode) -> bool {
        let rows = self.sidebar_rows();
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.sidebar.step(Nav::Up, rows),
            KeyCode::Down | KeyCode::Char('j') => self.sidebar.step(Nav::Down, rows),
            KeyCode::PageUp => self.sidebar.step(Nav::PageUp, rows),
            KeyCode::PageDown => self.sidebar.step(Nav::PageDown, rows),
            KeyCode::Char('g') | KeyCode::Home => self.sidebar.step(Nav::Top, rows),
            KeyCode::Char('G') | KeyCode::End => self.sidebar.step(Nav::Bottom, rows),
            KeyCode::Enter => self.sidebar_enter(),
            KeyCode::Esc | KeyCode::Right => self.sidebar.focused = false,
            _ => return false,
        }
        self.dirty = true;
        true
    }

    /// Enter in the sidebar: that section (Search with the box ready for typing), or that
    /// playlist opened in the Playlists view. The focus goes to the content.
    fn sidebar_enter(&mut self) {
        match self.sidebar.entry(self.sidebar.cursor.selected) {
            Some(Entry::View(View::Search)) => {
                self.pages.stack.clear();
                self.focus_search();
            }
            Some(Entry::View(v)) => self.go_to(v),
            Some(Entry::Playlist(i)) => {
                let Some(pl) = self.sidebar.playlists.get(i).cloned() else { return };
                self.go_to(View::Playlists);
                self.open_in_playlists(&pl);
                let rows = self.sidebar_rows();
                let row = self.sidebar.playlist_row(i);
                self.sidebar.point_at(row, rows);
            }
            Some(Entry::Heading(_) | Entry::Gap) | None => return,
        }
        self.sidebar.focused = false;
    }

    /// Opens a library playlist in the Playlists view, as Enter on its row there does.
    fn open_in_playlists(&mut self, pl: &Playlist) {
        let Some(i) = self.playlists.items.iter().position(|p| same_playlist(p, pl)) else {
            self.status = Some(format!("\"{}\" is not in your library any more", pl.name));
            return;
        };
        self.playlists.open = None;
        self.playlists.cursor.selected = i;
        self.playlists.cursor.fit(self.playlists.items.len(), self.rows);
        self.open_playlist();
    }

    fn page_key(&mut self, code: KeyCode) -> bool {
        let (h, w) = (self.page_rows(), self.page_width());
        // Without a browse source (the demo) a retry cannot help: `r` stays repeat there.
        let failed = self.browse.is_some() && self.shown_page().is_some_and(|p| matches!(p.load, Load::Failed(_)));
        let handled = match code {
            KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('h') => {
                self.pop_page();
                true
            }
            KeyCode::Char('r') if failed => {
                self.retry_page();
                true
            }
            KeyCode::Enter => {
                self.page_enter();
                true
            }
            KeyCode::Up | KeyCode::Char('k') => self.shown_page_mut().map(PageView::up).is_some(),
            KeyCode::Down | KeyCode::Char('j') => self.shown_page_mut().map(PageView::down).is_some(),
            // Along a shelf; elsewhere the arrows seek as in every view.
            KeyCode::Left => self.shown_page_mut().is_some_and(PageView::left),
            KeyCode::Right => self.shown_page_mut().is_some_and(PageView::right),
            KeyCode::PageUp => self.shown_page_mut().map(|p| p.page_up(h, w)).is_some(),
            KeyCode::PageDown => self.shown_page_mut().map(|p| p.page_down(h, w)).is_some(),
            KeyCode::Char('g') | KeyCode::Home => self.shown_page_mut().map(PageView::first).is_some(),
            KeyCode::Char('G') | KeyCode::End => self.shown_page_mut().map(PageView::last).is_some(),
            _ => false,
        };
        if handled {
            self.fit_shown_page();
            self.dirty = true;
        }
        handled
    }

    /// Enter on a page: a song plays (the rest of its shelf's songs, or of the track list, follow
    /// it in the queue); an album, playlist or artist opens; a station plays; the link opens its
    /// page.
    fn page_enter(&mut self) {
        enum Act {
            Link(String, String),
            Track(usize),
            ShelfSong(usize),
            Open(Item),
        }
        let Some(p) = self.shown_page() else { return };
        let act = match p.block() {
            Some(Block::Link) => p.link.as_ref().map(|(_, key)| Act::Link(key.clone(), p.title().to_string())),
            Some(Block::Tracks) => Some(Act::Track(p.tracks_cursor.selected)),
            Some(Block::Shelf(_)) => match p.item() {
                Some(Item::Song(_)) => p.selected_item_index().map(Act::ShelfSong),
                Some(item) => Some(Act::Open(item.clone())),
                None => None,
            },
            Some(Block::List(_)) => p.item().cloned().map(Act::Open),
            None => None,
        };
        match act {
            // The link's page is named after this one until it comes ("Charts" for New's link).
            Some(Act::Link(key, label)) => {
                let label = if key == CHARTS { "Charts".to_string() } else { label };
                self.open_page_labelled(&key, &label)
            }
            Some(Act::Track(i)) => self.play_list(ListRef::Page, i),
            Some(Act::ShelfSong(i)) => self.play_list(ListRef::Shelf, i),
            Some(Act::Open(item)) => self.open_item(item),
            None => {}
        }
    }

    /// Opens an item from a page: an album's page (from the library when the page is a library
    /// one, or the album has no catalogue id), a playlist (a library one from the library, a
    /// catalogue one from Apple Music), an artist's page (the library's artists open their
    /// library page), a station plays.
    pub(crate) fn open_item(&mut self, item: Item) {
        let from_library = self.shown_page().is_some_and(|p| p.key.starts_with("library:"));
        match item {
            Item::Song(_) => {}
            Item::Album(a) => self.open_album_item(a, from_library),
            Item::Playlist(pl) => self.open_playlist_item(pl),
            Item::Artist(a) if from_library => self.open_library_artist(a),
            Item::Artist(a) => match a.catalog_id.clone() {
                Some(id) => self.open_page_labelled(&format!("artist:{id}"), &a.name),
                None => self.status = Some(format!("{} has no page on Apple Music", a.name)),
            },
            Item::Station(s) => self.play_station(s),
            // Built by the search track (a genre's or a room's page) and the radio track.
            Item::Category(c) => self.status = Some(format!("{} cannot be opened yet", c.name)),
            Item::Show(s) => self.status = Some(format!("{} cannot be played yet", s.name)),
        }
        self.dirty = true;
    }

    fn open_album_item(&mut self, album: Album, from_library: bool) {
        let local = if from_library || album.catalog_id.is_none() {
            match self.catalog.album_songs(&album) {
                Ok(songs) if !songs.is_empty() => Some(songs),
                Ok(_) => None,
                Err(e) if album.catalog_id.is_none() => {
                    self.status = Some(format!("Loading the album failed: {e:#}"));
                    return;
                }
                Err(_) => None,
            }
        } else {
            None
        };
        match (local, album.catalog_id.clone()) {
            (None, Some(id)) => self.open_page_hinted(&format!("album:{id}"), &album.name, album_line(&album)),
            (songs, _) => {
                let page = Page { title: album.name.clone(), subtitle: album_line(&album), ..Page::default() };
                let key = format!("library:album:{}", album.library_id.as_deref().unwrap_or(&album.name));
                self.push_page(PageView::local(key, page, songs.unwrap_or_default(), None));
            }
        }
    }

    fn open_playlist_item(&mut self, pl: Playlist) {
        let by = pl.curator.clone().filter(|c| !c.trim().is_empty()).unwrap_or_default();
        if pl.library_id.is_some() {
            match self.catalog.playlist_songs(&pl) {
                Ok(songs) if !songs.is_empty() || pl.catalog_id.is_none() => {
                    let subtitle = if by.is_empty() { count(songs.len(), "song") } else { format!("{by} · {}", count(songs.len(), "song")) };
                    let notes = pl.description.clone().unwrap_or_default();
                    let page = Page { title: pl.name.clone(), subtitle, notes, ..Page::default() };
                    let key = format!("library:playlist:{}", pl.library_id.as_deref().unwrap_or(&pl.name));
                    self.push_page(PageView::local(key, page, songs, None));
                    return;
                }
                Err(e) if pl.catalog_id.is_none() => {
                    self.status = Some(format!("Loading the playlist failed: {e:#}"));
                    return;
                }
                _ => {}
            }
        }
        match pl.catalog_id.clone() {
            Some(id) => self.open_page_hinted(&format!("playlist:{id}"), &pl.name, by),
            None => self.status = Some(format!("\"{}\" could not be opened", pl.name)),
        }
    }

    /// An artist from the library's Artists: their albums and songs in the library, and a line
    /// to their page on Apple Music.
    fn open_library_artist(&mut self, artist: Artist) {
        let name = artist.name.trim().to_string();
        let folded = fold(&name);
        let same = |s: &str| fold(s) == folded;
        let mut songs = if name.is_empty() { Ok(Vec::new()) } else { self.catalog.search_local(&name, SEARCH_LIMIT) };
        let mut albums = if name.is_empty() { Ok(Vec::new()) } else { self.catalog.search_albums(&name, ARTIST_ALBUMS) };
        if let Err(e) = songs.as_ref().map(|_| ()).and(albums.as_ref().map(|_| ())) {
            self.status = Some(format!("Reading the library failed: {e:#}"));
        }
        let mut songs: Vec<Song> = songs.as_mut().map(std::mem::take).unwrap_or_default();
        songs.retain(|s| same(&s.artist) || s.album_artist.as_deref().is_some_and(same));
        songs.sort_by_cached_key(|s| (fold(&s.album), s.disc_number.unwrap_or(1), s.track_number.unwrap_or(u32::MAX), fold(&s.name)));
        let mut albums: Vec<Album> = albums.as_mut().map(std::mem::take).unwrap_or_default();
        albums.retain(|a| same(&a.artist));
        albums.sort_by_cached_key(|a| (fold(&a.name), a.year));
        let subtitle = format!("In your library: {}, {}", count(albums.len(), "album"), count(songs.len(), "song"));
        let link = artist.catalog_id.as_ref().map(|id| ("Open the Apple Music page".to_string(), format!("artist:{id}")));
        let shelves = if albums.is_empty() {
            Vec::new()
        } else {
            vec![Shelf { title: "Albums".into(), items: albums.into_iter().map(Item::Album).collect() }]
        };
        let page = Page { title: name.clone(), subtitle, notes: String::new(), shelves };
        self.push_page(PageView::local(format!("library:artist:{name}"), page, songs, link));
    }

    /// `a` and `A` on a page: the song under the cursor, or every song of a library album or
    /// playlist on a shelf (an Apple Music one's are known once it is open).
    pub(crate) fn page_selection_for_queue(&mut self) -> Option<Vec<Arc<Song>>> {
        let p = self.shown_page()?;
        if p.block() == Some(Block::Tracks) {
            return Some(p.song().filter(|s| playable(s)).map(|s| vec![Arc::new(s.clone())]).unwrap_or_default());
        }
        let all = |songs: Vec<Song>| -> Vec<Arc<Song>> { songs.into_iter().filter(playable).map(Arc::new).collect() };
        match p.item()?.clone() {
            Item::Song(s) => Some(if playable(&s) { vec![Arc::new(s)] } else { Vec::new() }),
            Item::Album(a) => match self.catalog.album_songs(&a) {
                Ok(songs) if !songs.is_empty() => Some(all(songs)),
                _ => {
                    self.status = Some("Open the album (Enter) to add its songs".into());
                    self.dirty = true;
                    None
                }
            },
            Item::Playlist(pl) => match pl.library_id.is_some().then(|| self.catalog.playlist_songs(&pl)) {
                Some(Ok(songs)) if !songs.is_empty() => Some(all(songs)),
                _ => {
                    self.status = Some("Open the playlist (Enter) to add its songs".into());
                    self.dirty = true;
                    None
                }
            },
            Item::Artist(_) | Item::Station(_) | Item::Category(_) | Item::Show(_) => None,
        }
    }

    // ---- stations ----

    /// Plays an algorithmic station: its first songs are asked for, and when they come the queue
    /// becomes them (what plays now plays on meanwhile). A live station cannot be played yet,
    /// and says so.
    pub(crate) fn start_station(&mut self, station: Station) {
        self.dirty = true;
        if station.live {
            self.status = Some(LIVE_RADIO.into());
            return;
        }
        let Some(ask) = self.browse.as_mut() else {
            self.status = Some(format!("{}: {NOT_CONNECTED}", station.name));
            return;
        };
        ask(BrowseRequest::StationTracks(station.id.clone()));
        self.status = Some(format!("Starting {}...", station.name));
        self.status_sticky = false;
        self.pages.station = Some(StationPlay { station, started: false, pending: true, asked_at: None, resume: false, dry: 0 });
    }

    /// Songs for the station arrived (see [`crate::inbox::Update::StationTracks`]). Only the
    /// answer the station waits for counts, once. The first ones replace the queue and the first
    /// plays; later ones follow the queue (without songs already in it), and play at once when
    /// the queue ran out meanwhile. Empty answers in a row stop the station. When the queue ran
    /// out and an empty answer comes, nothing plays and no event will come to ask again, so the
    /// station asks again at once (still to resume playback), until it gives up after
    /// [`STATION_DRY_LIMIT`] empty answers. Why a request failed (the worker's
    /// [`STATION_FAILED`] word, just before) stays on the status line under the station's name.
    pub(crate) fn station_songs(&mut self, station_id: String, songs: Vec<Song>) {
        let Some(st) = self.pages.station.as_mut() else { return };
        if !st.pending || st.station.id != station_id {
            return;
        }
        st.pending = false;
        let resume = std::mem::take(&mut st.resume);
        let started = st.started;
        let mut known: HashSet<String> =
            if started { self.queue.entries().iter().filter_map(|e| e.song.catalog_id.clone()).collect() } else { HashSet::new() };
        let fresh: Vec<Arc<Song>> =
            songs.into_iter().filter(|s| s.catalog_id.as_ref().is_some_and(|id| known.insert(id.clone()))).map(Arc::new).collect();
        self.dirty = true;
        if fresh.is_empty() {
            st.dry += 1;
            let name = st.station.name.clone();
            let ended = !started || st.dry >= STATION_DRY_LIMIT;
            if ended {
                self.pages.station = None;
            } else if resume {
                // Asked again by the maybe_station_refill that follows every inbox poll (not
                // while no song can play: then the user's next play asks).
                st.resume = true;
                st.asked_at = None;
            }
            let reason = self.status.as_deref().and_then(|s| s.strip_prefix(STATION_FAILED)).map(str::to_owned);
            let message = match (reason, started) {
                (Some(why), false) => Some(format!("{name} could not start: {why}")),
                (Some(why), true) => Some(format!("{name}: {why}")),
                (None, false) => Some(format!("{name} has nothing to play right now")),
                (None, true) if ended => Some(format!("{name}: Apple Music sent no more songs for now")),
                (None, true) => None,
            };
            if let Some(message) = message {
                self.background_status(message);
            }
            return;
        }
        st.dry = 0;
        if !started {
            // play_all ends any station (the user's own plays do): this one starts with it.
            let st = self.pages.station.take();
            self.play_all(fresh, false);
            if let Some(mut st) = st {
                st.started = true;
                self.pages.station = Some(st);
            }
            if self.status.as_deref().is_some_and(|s| s.starts_with("Starting ")) {
                self.status = None;
            }
            return;
        }
        self.queue.add(fresh);
        self.queue_cursor.fit(self.queue.len(), self.rows);
        if resume && !self.player.halted && self.player.state == PlayState::Stopped && self.queue.advance(false) {
            self.start_current(None, true);
        }
        self.update_prefetch();
    }

    /// While a station plays: more of its songs are asked for once at most [`STATION_AHEAD`]
    /// follow the current one, at most once per song, never while no song can play (a refused
    /// sign-in must not turn into repeated requests). Called wherever Autoplay is considered.
    pub(crate) fn maybe_station_refill(&mut self) {
        let Some(st) = self.pages.station.as_mut() else { return };
        if !st.started || st.pending || self.player.halted {
            return;
        }
        let Some(pos) = self.queue.pos() else { return };
        if pos + 1 + STATION_AHEAD < self.queue.len() || st.asked_at == Some(pos) {
            return;
        }
        let Some(ask) = self.browse.as_mut() else { return };
        ask(BrowseRequest::StationTracks(st.station.id.clone()));
        st.pending = true;
        st.asked_at = Some(pos);
    }

    /// The queue ran out (its last song ended): the station's next songs start playback when
    /// they come, and are asked for again if none are on their way.
    pub(crate) fn station_ran_out(&mut self) {
        if let Some(st) = self.pages.station.as_mut().filter(|s| s.started) {
            st.resume = true;
            if !st.pending {
                st.asked_at = None;
            }
        }
    }
}

/// Whether two playlists are the same library playlist (by library id, else by name).
fn same_playlist(a: &Playlist, b: &Playlist) -> bool {
    match (&a.library_id, &b.library_id) {
        (Some(x), Some(y)) => x == y,
        _ => a.name == b.name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::FakeCatalog;
    use crate::engine::RecordingEngine;
    use crate::inbox::{inbox, Notifier, Update};
    use crate::state::Saved;
    use crossterm::event::{KeyEvent, KeyModifiers};
    use prestissimo_protocol::{Command, Event};
    use std::cell::RefCell;
    use std::rc::Rc;

    type TestApp = App<FakeCatalog, RecordingEngine>;
    type Asked = Rc<RefCell<Vec<BrowseRequest>>>;

    /// Library song `i`: "Track {i}" by "Local Band" (songs 0 to 5, albums "First" and "Second")
    /// or "Other Band" (6 to 9).
    fn lib_song(i: usize) -> Song {
        let (artist, album) = if i < 6 { ("Local Band", if i < 3 { "First" } else { "Second" }) } else { ("Other Band", "Third") };
        Song {
            catalog_id: Some(format!("c{i}")),
            library_id: Some(format!("i.{i}")),
            name: format!("Track {i}"),
            artist: artist.into(),
            album: album.into(),
            album_artist: Some(artist.into()),
            duration_ms: 200_000,
            track_number: Some(i as u32 % 3 + 1),
            ..Song::default()
        }
    }

    fn catalog() -> FakeCatalog {
        let road = Playlist { name: "Road Trip".into(), library_id: Some("p.road".into()), ..Playlist::default() };
        let chill = Playlist { name: "Chill".into(), library_id: Some("p.chill".into()), ..Playlist::default() };
        FakeCatalog::new((0..10).map(lib_song).collect()).with_playlist(road, vec![7, 1, 4]).with_playlist(chill, vec![2])
    }

    /// A made-up catalogue song.
    fn song(id: &str) -> Song {
        Song { catalog_id: Some(id.into()), name: format!("Song {id}"), artist: "Made Up Artist".into(), duration_ms: 180_000, ..Song::default() }
    }

    fn album(id: &str) -> Album {
        Album { catalog_id: Some(id.into()), name: format!("Album {id}"), artist: "Made Up Artist".into(), year: Some(2020), ..Album::default() }
    }

    fn station(id: &str, live: bool) -> Station {
        Station { id: id.into(), name: format!("Station {id}"), subtitle: "Made up".into(), live, artwork: None }
    }

    fn shelf(title: &str, items: Vec<Item>) -> Shelf {
        Shelf { title: title.into(), items }
    }

    /// Home: songs, albums, playlists (one catalogue, one in the library), artists, stations.
    fn home() -> Page {
        let catalogue_list = Playlist { name: "Editors' Picks".into(), catalog_id: Some("pl.picks".into()), curator: Some("Curators".into()), ..Playlist::default() };
        let library_list = Playlist { name: "Road Trip".into(), library_id: Some("p.road".into()), catalog_id: Some("pl.road".into()), ..Playlist::default() };
        Page {
            title: "Home".into(),
            subtitle: String::new(),
            notes: String::new(),
            shelves: vec![
                shelf("Top Picks", ["s1", "s2", "s3"].iter().map(|id| Item::Song(song(id))).collect()),
                shelf("Recently Played", vec![Item::Album(album("a1")), Item::Album(album("a2"))]),
                shelf("Made for You", vec![Item::Playlist(catalogue_list), Item::Playlist(library_list)]),
                shelf("Artists", vec![Item::Artist(Artist { catalog_id: Some("ar1".into()), name: "Made Up Artist".into(), ..Artist::default() })]),
                shelf("Stations", vec![Item::Station(station("ra.1", false)), Item::Station(station("ra.live", true))]),
            ],
        }
    }

    struct T {
        a: TestApp,
        asked: Asked,
        n: Notifier,
    }

    impl T {
        fn new(view: View, width: u16) -> T {
            let mut a = App::new(catalog(), RecordingEngine::default(), Saved { view, ..Saved::default() }).with_seed(3);
            let (n, inbox) = inbox();
            a.set_inbox(inbox);
            let asked: Asked = Rc::default();
            let log = asked.clone();
            a.set_browse_source(move |r| log.borrow_mut().push(r));
            a.resize(width, 30);
            a.engine_mut().take_sent();
            T { a, asked, n }
        }

        fn key(&mut self, code: KeyCode) {
            let mods = match code {
                KeyCode::Char(c) if c.is_ascii_uppercase() => KeyModifiers::SHIFT,
                _ => KeyModifiers::NONE,
            };
            self.a.handle_key(KeyEvent::new(code, mods));
            self.a.prepare();
        }

        fn ch(&mut self, c: char) {
            self.key(KeyCode::Char(c));
        }

        fn alt(&mut self, c: char) {
            self.a.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT));
            self.a.prepare();
        }

        fn answer(&mut self, key: &str, page: Result<Page, String>) {
            self.n.send(Update::Page { key: key.into(), page });
            self.a.poll_inbox();
        }

        fn stations(&mut self, id: &str, songs: Vec<Song>) {
            self.n.send(Update::StationTracks { station_id: id.into(), songs });
            self.a.poll_inbox();
        }

        fn take_asked(&self) -> Vec<BrowseRequest> {
            std::mem::take(&mut *self.asked.borrow_mut())
        }

        fn page(&self) -> &PageView {
            self.a.shown_page().expect("a page is shown")
        }

        fn sent(&mut self) -> Vec<Command> {
            self.a.engine_mut().take_sent()
        }

        fn queue_ids(&self) -> Vec<String> {
            self.a.queue().entries().iter().map(|e| e.song.catalog_id.clone().unwrap_or_default()).collect()
        }

        fn cur(&self) -> String {
            self.a.queue().current().and_then(|s| s.catalog_id.clone()).unwrap_or_default()
        }

        /// Selects block `b` of the page shown, from its top.
        fn to_block(&mut self, b: usize) {
            self.ch('g');
            while self.page().sel < b {
                let before = (self.page().sel, self.page().tracks_cursor.selected, self.page().list_cursor.selected);
                self.key(KeyCode::Down);
                let after = (self.page().sel, self.page().tracks_cursor.selected, self.page().list_cursor.selected);
                assert_ne!(before, after, "Down moves");
            }
        }

        /// Home shown and answered.
        fn home(width: u16) -> T {
            let mut t = T::new(View::Home, width);
            assert_eq!(t.take_asked(), [BrowseRequest::Page(HOME.into())]);
            t.answer(HOME, Ok(home()));
            t
        }
    }

    fn page(key: &str) -> BrowseRequest {
        BrowseRequest::Page(key.into())
    }

    // ---- navigation ----

    #[test]
    fn the_start_page_is_asked_for_once_a_source_is_hooked_up_and_loads() {
        let mut a = App::new(catalog(), RecordingEngine::default(), Saved { view: View::Home, ..Saved::default() });
        assert_eq!(a.view(), View::Home);
        assert_eq!(a.shown_page().unwrap().load, Load::Failed(NOT_CONNECTED.into()), "nothing to ask yet");
        let asked: Asked = Rc::default();
        let log = asked.clone();
        a.set_browse_source(move |r| log.borrow_mut().push(r));
        assert_eq!(*asked.borrow(), [page(HOME)]);
        assert_eq!(a.shown_page().unwrap().load, Load::Loading);
        let (n, inbox) = inbox();
        a.set_inbox(inbox);
        n.send(Update::Page { key: HOME.into(), page: Ok(home()) });
        a.poll_inbox();
        let p = a.shown_page().unwrap();
        assert_eq!(p.load, Load::Ready);
        assert_eq!(p.blocks.len(), 5, "one block per shelf");
        assert_eq!(a.engine_mut().take_sent(), vec![Command::SetVolume { volume: 0.5 }], "pages never touch the engine");
    }

    #[test]
    fn digits_reach_every_section_and_alt_digits_reach_them_while_typing() {
        let mut t = T::new(View::Search, 120);
        let want = [View::Home, View::New, View::Radio, View::Search, View::Songs, View::Albums, View::Artists, View::Playlists, View::Queue];
        for (d, v) in ('1'..='9').zip(want) {
            t.ch(d);
            assert_eq!(t.a.view(), v, "{d}");
        }
        // The section pages were asked for once each, as they were first shown.
        assert_eq!(t.take_asked(), [page(HOME), page(NEW), page(RADIO), page(ARTISTS)]);
        t.ch('/');
        for c in "99 luft".chars() {
            t.ch(c);
        }
        assert_eq!(t.a.search_query(), "99 luft", "digits are text in the box");
        t.alt('2');
        assert_eq!(t.a.view(), View::New);
        assert!(t.take_asked().is_empty(), "New is kept: not asked again");
        t.alt('4');
        assert_eq!(t.a.view(), View::Search);
        assert_eq!(t.a.search_query(), "99 luft");
    }

    #[test]
    fn the_sidebar_shows_at_100_columns_b_toggles_it_and_tab_moves_the_focus() {
        let mut t = T::new(View::Songs, 120);
        assert!(t.a.sidebar_shown());
        t.a.resize(99, 30);
        assert!(!t.a.sidebar_shown(), "below 100 columns there is no room");
        t.key(KeyCode::Tab);
        assert!(!t.a.sidebar.focused, "Tab does nothing without a sidebar");
        t.a.resize(100, 30);
        assert!(t.a.sidebar_shown());
        t.key(KeyCode::Tab);
        assert!(t.a.sidebar.focused);
        assert_eq!(t.a.sidebar.entry(t.a.sidebar.cursor.selected), Some(Entry::View(View::Songs)), "on where the user is");
        t.key(KeyCode::Tab);
        assert!(!t.a.sidebar.focused, "Tab goes back to the content");
        t.key(KeyCode::Tab);
        t.ch('b');
        assert!(!t.a.sidebar_shown() && !t.a.sidebar.focused, "b hides it and the focus leaves it");
        assert!(!t.a.saved().sidebar, "the choice is saved");
        t.a.resize(160, 30);
        assert!(!t.a.sidebar_shown(), "off stays off on a wide window");
        t.ch('b');
        assert!(t.a.sidebar_shown() && t.a.saved().sidebar);
        // The saved choice is where a new app starts.
        let off = App::new(catalog(), RecordingEngine::default(), Saved { sidebar: false, ..Saved::default() });
        assert!(!off.saved().sidebar);
    }

    #[test]
    fn the_sidebar_moves_over_its_headings_and_enter_opens_sections_and_playlists() {
        let mut t = T::new(View::Home, 120);
        t.take_asked();
        t.key(KeyCode::Tab);
        assert_eq!(t.a.sidebar.cursor.selected, 0, "Home");
        for _ in 0..3 {
            t.key(KeyCode::Down);
        }
        assert_eq!(t.a.sidebar.entry(t.a.sidebar.cursor.selected), Some(Entry::View(View::Search)));
        t.key(KeyCode::Down);
        assert_eq!(t.a.sidebar.entry(t.a.sidebar.cursor.selected), Some(Entry::View(View::RecentlyAdded)), "over the Library heading");
        t.key(KeyCode::Enter);
        assert_eq!(t.a.view(), View::RecentlyAdded);
        assert!(!t.a.sidebar.focused, "Enter hands the focus to the content");
        assert_eq!(t.take_asked(), [page(RECENTLY_ADDED)]);
        // Up from Recently Added skips the heading back to Search; Enter there opens the box.
        t.key(KeyCode::Tab);
        t.key(KeyCode::Up);
        t.key(KeyCode::Enter);
        assert!(t.a.search_focused());
        t.key(KeyCode::Esc);
        // A playlist of the sidebar opens in the Playlists view.
        t.key(KeyCode::Tab);
        let row = t.a.sidebar.playlist_row(1);
        while t.a.sidebar.cursor.selected < row {
            t.key(KeyCode::Down);
        }
        assert_eq!(t.a.sidebar.entry(row), Some(Entry::Playlist(1)));
        t.key(KeyCode::Enter);
        assert_eq!(t.a.view(), View::Playlists);
        assert_eq!(t.a.playlists.open.as_ref().map(|o| o.item.name.as_str()), Some("Chill"));
        assert_eq!(t.a.sidebar_current(), row, "the sidebar marks the open playlist");
        // To the end: Queue, below the playlists.
        t.key(KeyCode::Tab);
        t.ch('G');
        assert_eq!(t.a.sidebar.entry(t.a.sidebar.cursor.selected), Some(Entry::View(View::Queue)));
        t.key(KeyCode::Enter);
        assert_eq!(t.a.view(), View::Queue);
    }

    #[test]
    fn open_page_pushes_esc_walks_back_and_a_section_key_starts_afresh() {
        let mut t = T::home(120);
        t.ch('5');
        assert_eq!(t.a.view(), View::Songs);
        t.a.open_page("artist:ar9");
        assert_eq!(t.take_asked(), [page("artist:ar9")]);
        assert_eq!(t.page().key, "artist:ar9", "on top of the Songs view");
        t.a.open_page("album:al9");
        assert_eq!(t.a.pages.stack.len(), 2);
        t.key(KeyCode::Esc);
        assert_eq!(t.page().key, "artist:ar9");
        t.key(KeyCode::Esc);
        assert!(t.a.shown_page().is_none());
        assert_eq!(t.a.view(), View::Songs, "back where it started");
        // A section key closes the pages on top.
        t.a.open_page("artist:ar9");
        t.ch('1');
        assert!(t.a.pages.stack.is_empty());
        assert_eq!(t.page().key, HOME);
        assert_eq!(t.page().load, Load::Ready, "Home was kept");
        t.key(KeyCode::Esc);
        assert_eq!(t.page().key, HOME, "Esc on a section page stays");
        // `/` from a page goes to the search box.
        t.a.open_page("artist:ar9");
        t.ch('/');
        assert!(t.a.search_focused() && t.a.pages.stack.is_empty());
        // The stack keeps the newest pages only.
        t.key(KeyCode::Esc);
        for i in 0..MAX_STACK + 5 {
            t.a.open_page(&format!("artist:{i}"));
        }
        assert_eq!(t.a.pages.stack.len(), MAX_STACK);
        assert_eq!(t.page().key, format!("artist:{}", MAX_STACK + 4));
    }

    // ---- shelves ----

    #[test]
    fn shelves_move_up_down_left_right_and_by_screen() {
        let mut t = T::home(120);
        let cards = cards_fit(t.a.page_width());
        assert_eq!(cards, (120 - crate::sidebar::WIDTH as usize - 4) / CARD_W);
        assert_eq!(t.page().sel, 0);
        t.key(KeyCode::Right);
        t.key(KeyCode::Right);
        assert_eq!(t.page().shelf_pos[0].item, 2);
        t.key(KeyCode::Right);
        assert_eq!(t.page().shelf_pos[0].item, 2, "stays on the last");
        assert!(t.sent().is_empty(), "Left and Right move along a shelf, they do not seek");
        t.key(KeyCode::Down);
        assert_eq!(t.page().sel, 1);
        t.key(KeyCode::Right);
        t.key(KeyCode::Up);
        assert_eq!((t.page().sel, t.page().shelf_pos[0].item), (0, 2), "each shelf remembers its place");
        t.key(KeyCode::Left);
        assert_eq!(t.page().shelf_pos[0].item, 1);
        t.ch('G');
        assert_eq!(t.page().sel, 4);
        t.ch('g');
        assert_eq!(t.page().sel, 0);
        // A short window: PageDown moves by a screen of shelves and keeps the selection in view.
        t.a.resize(120, 16);
        let body = t.a.page_rows();
        t.key(KeyCode::PageDown);
        assert_eq!(t.page().sel, (body / SHELF_ROWS).max(1));
        let placed = t.page().place(t.page().top, body, t.a.page_width());
        assert!(placed.iter().any(|p| p.block == t.page().sel && !p.clipped), "{placed:?}");
        t.key(KeyCode::PageUp);
        assert_eq!(t.page().sel, 0);
        assert_eq!(t.page().top, 0);
    }

    #[test]
    fn a_long_shelf_scrolls_to_keep_the_selected_card_in_view() {
        let mut t = T::new(View::Home, 100);
        let items = (0..40).map(|i| Item::Song(song(&format!("s{i}")))).collect();
        t.answer(HOME, Ok(Page { shelves: vec![shelf("Long", items)], ..Page::default() }));
        let cards = cards_fit(t.a.page_width());
        for i in 1..40 {
            t.key(KeyCode::Right);
            let pos = t.page().shelf_pos[0];
            assert_eq!(pos.item, i);
            assert!(pos.left <= i && i < pos.left + cards, "{pos:?} with {cards} cards");
        }
        t.ch('g');
        assert_eq!(t.page().shelf_pos[0].item, 39, "g is the first shelf, not the first card");
        for _ in 0..39 {
            t.key(KeyCode::Left);
        }
        assert_eq!(t.page().shelf_pos[0], ShelfPos { item: 0, left: 0 });
    }

    #[test]
    fn enter_on_a_song_plays_it_and_queues_the_rest_of_its_shelf() {
        let mut t = T::home(120);
        t.key(KeyCode::Right);
        t.key(KeyCode::Enter);
        assert_eq!(t.cur(), "s2");
        assert_eq!(t.queue_ids(), ["s2", "s3"], "the shelf's songs from it on");
        assert_eq!(t.sent()[0], Command::Play { catalog_id: "s2".into(), position: None });
        assert!(t.a.page_selection_for_queue().is_some());
    }

    #[test]
    fn enter_on_an_album_opens_its_page_with_its_tracks_on_top() {
        let mut t = T::home(120);
        t.to_block(1);
        t.key(KeyCode::Enter);
        assert_eq!(t.take_asked(), [page("album:a1")]);
        assert_eq!(t.page().load, Load::Loading);
        assert_eq!(t.page().title(), "Album a1", "named after the album until it comes");
        assert!(!t.a.list_open(), "nothing to play yet");
        // The worker's album page: its tracks first, then the extras.
        let extras = shelf("More by Made Up Artist", vec![Item::Album(album("a7"))]);
        let tracks = shelf(TRACKS, ["t1", "t2", "t3"].iter().map(|id| Item::Song(song(id))).collect());
        let answer = Page { title: "Album a1".into(), subtitle: "Made Up Artist · 2020".into(), notes: "Made-up notes.".into(), shelves: vec![tracks, extras] };
        t.answer("album:a1", Ok(answer));
        let p = t.page();
        assert_eq!(p.blocks, [Block::Tracks, Block::Shelf(0)]);
        assert_eq!(p.tracks.len(), 3);
        assert!(t.a.list_open(), "the action line and P and S");
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        assert_eq!(t.cur(), "t2");
        assert_eq!(t.queue_ids(), ["t2", "t3"]);
        t.ch('S');
        assert_eq!(t.a.queue().len(), 3, "S plays all of it");
        t.ch('P');
        assert_eq!(t.queue_ids(), ["t1", "t2", "t3"]);
        assert_eq!(t.cur(), "t1");
        // Down past the last track: the extras.
        t.ch('g');
        for _ in 0..3 {
            t.key(KeyCode::Down);
        }
        assert_eq!(t.page().block(), Some(Block::Shelf(0)));
        t.key(KeyCode::Up);
        assert_eq!((t.page().block(), t.page().tracks_cursor.selected), (Some(Block::Tracks), 2), "back onto the last track");
        t.key(KeyCode::Esc);
        assert_eq!(t.page().key, HOME);
    }

    #[test]
    fn enter_on_playlists_opens_catalogue_ones_from_apple_music_and_library_ones_from_the_library() {
        let mut t = T::home(120);
        t.to_block(2);
        t.key(KeyCode::Enter);
        assert_eq!(t.take_asked(), [page("playlist:pl.picks")]);
        assert_eq!(t.page().title(), "Editors' Picks");
        let songs = shelf(TRACKS, vec![Item::Song(song("p1")), Item::Song(song("p2"))]);
        t.answer("playlist:pl.picks", Ok(Page { shelves: vec![songs], ..Page::default() }));
        assert_eq!(t.page().tracks.len(), 2);
        assert_eq!(t.page().page.subtitle, "Curators", "the curator when the page has no subtitle");
        t.key(KeyCode::Esc);
        // The library one: its songs from the library at once, nothing asked.
        t.key(KeyCode::Right);
        t.key(KeyCode::Enter);
        assert!(t.take_asked().is_empty());
        let p = t.page();
        assert!(p.local);
        assert_eq!(p.title(), "Road Trip");
        let names: Vec<&str> = p.tracks.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Track 7", "Track 1", "Track 4"]);
        t.ch('P');
        assert_eq!(t.queue_ids(), ["c7", "c1", "c4"]);
    }

    #[test]
    fn enter_on_an_artist_opens_their_page_and_on_stations_plays_or_says_why_not() {
        let mut t = T::home(120);
        t.to_block(3);
        t.key(KeyCode::Enter);
        assert_eq!(t.take_asked(), [page("artist:ar1")]);
        assert_eq!(t.page().title(), "Made Up Artist");
        t.key(KeyCode::Esc);
        // The live station: a plain message, nothing asked, nothing played.
        t.to_block(4);
        t.key(KeyCode::Right);
        t.key(KeyCode::Enter);
        assert_eq!(t.a.status(), Some(LIVE_RADIO));
        assert!(t.take_asked().is_empty());
        assert!(t.a.pages.station.is_none());
        // The algorithmic one: its songs are asked for.
        t.key(KeyCode::Left);
        t.key(KeyCode::Enter);
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.1".into())]);
        assert_eq!(t.a.status(), Some("Starting Station ra.1..."));
    }

    #[test]
    fn the_librarys_artists_list_opens_an_artists_library_page_with_a_line_to_apple_music() {
        let mut t = T::new(View::Artists, 120);
        assert_eq!(t.take_asked(), [page(ARTISTS)]);
        let artists = ["Local Band", "Other Band"]
            .iter()
            .enumerate()
            .map(|(i, n)| Item::Artist(Artist { catalog_id: Some(format!("ar{i}")), name: n.to_string(), ..Artist::default() }))
            .collect();
        t.answer(ARTISTS, Ok(Page { title: "Artists".into(), shelves: vec![shelf("Artists", artists)], ..Page::default() }));
        assert_eq!(t.page().blocks, [Block::List(0)], "a list, not a shelf");
        t.key(KeyCode::Down);
        t.key(KeyCode::Up);
        t.key(KeyCode::Enter);
        let p = t.page();
        assert_eq!(p.title(), "Local Band");
        assert_eq!(p.page.subtitle, "In your library: 2 albums, 6 songs");
        assert_eq!(p.blocks, [Block::Link, Block::Shelf(0), Block::Tracks]);
        assert!(t.take_asked().is_empty(), "all from the library");
        // P plays the artist's songs, album by album.
        t.ch('P');
        assert_eq!(t.queue_ids(), ["c0", "c1", "c2", "c3", "c4", "c5"]);
        // An album of theirs opens from the library.
        t.to_block(1);
        t.key(KeyCode::Right);
        t.key(KeyCode::Enter);
        assert_eq!(t.page().title(), "Second");
        assert_eq!(t.page().tracks.len(), 3);
        t.key(KeyCode::Esc);
        // The line to Apple Music.
        t.ch('g');
        t.key(KeyCode::Enter);
        assert_eq!(t.take_asked(), [page("artist:ar0")]);
        assert_eq!(t.page().title(), "Local Band");
        t.key(KeyCode::Esc);
        t.key(KeyCode::Esc);
        assert_eq!(t.page().key, ARTISTS);
    }

    #[test]
    fn new_leads_to_the_charts() {
        let mut t = T::new(View::New, 120);
        t.take_asked();
        t.answer(NEW, Ok(Page { shelves: vec![shelf("New This Week", vec![Item::Album(album("n1"))])], ..Page::default() }));
        assert_eq!(t.page().blocks, [Block::Link, Block::Shelf(0)]);
        t.key(KeyCode::Enter);
        assert_eq!(t.take_asked(), [page(CHARTS)]);
        assert_eq!(t.page().title(), "Charts");
    }

    // ---- loading ----

    #[test]
    fn a_failed_page_says_why_and_r_asks_again() {
        let mut t = T::new(View::Radio, 120);
        assert_eq!(t.take_asked(), [page(RADIO)]);
        assert_eq!(t.page().load, Load::Loading);
        t.answer(RADIO, Err("offline".into()));
        assert_eq!(t.page().load, Load::Failed("offline".into()));
        let repeat = t.a.queue().repeat();
        t.ch('r');
        assert_eq!(t.take_asked(), [page(RADIO)], "r retries");
        assert_eq!(t.a.queue().repeat(), repeat, "and is not repeat here");
        assert_eq!(t.page().load, Load::Loading);
        t.answer(RADIO, Ok(Page { shelves: vec![shelf("Stations", vec![Item::Station(station("ra.2", false))])], ..Page::default() }));
        assert_eq!(t.page().load, Load::Ready);
        t.ch('r');
        assert_ne!(t.a.queue().repeat(), repeat, "on a page that loaded, r is repeat again");
    }

    #[test]
    fn answers_for_pages_no_longer_open_are_ignored() {
        let mut t = T::home(120);
        t.a.open_page("artist:gone");
        t.key(KeyCode::Esc);
        t.a.take_dirty();
        t.answer("artist:gone", Ok(home()));
        assert!(!t.a.take_dirty(), "nothing waits for it");
        assert_eq!(t.page().key, HOME);
        // The same answer twice: the second changes nothing.
        t.a.open_page("artist:here");
        t.answer("artist:here", Ok(Page { title: "Here".into(), ..Page::default() }));
        assert_eq!(t.page().title(), "Here");
        t.answer("artist:here", Ok(Page { title: "Again".into(), ..Page::default() }));
        assert_eq!(t.page().title(), "Here");
        // A late failure for a page already shown changes nothing either.
        t.answer("artist:here", Err("offline".into()));
        assert_eq!(t.page().load, Load::Ready);
    }

    #[test]
    fn a_stale_section_page_is_asked_for_again_and_stays_on_screen_until_the_fresh_one_comes() {
        let mut t = T::home(120);
        t.ch('2');
        t.take_asked();
        t.ch('1');
        assert!(t.take_asked().is_empty(), "fresh: shown as it is");
        t.a.pages.life = Duration::ZERO;
        t.ch('2');
        t.take_asked();
        t.ch('1');
        assert_eq!(t.take_asked(), [page(HOME)]);
        let p = t.page();
        assert!(p.refreshing && p.load == Load::Ready && p.blocks.len() == 5, "the old one stays meanwhile");
        let mut fresh = home();
        fresh.shelves.truncate(2);
        t.answer(HOME, Ok(fresh));
        assert!(!t.page().refreshing);
        assert_eq!(t.page().blocks.len(), 2);
        // A refresh that fails keeps the page.
        t.ch('2');
        t.ch('1');
        t.answer(HOME, Err("offline".into()));
        assert_eq!(t.page().load, Load::Ready);
        assert_eq!(t.page().blocks.len(), 2);
    }

    // ---- stations ----

    fn playing(t: &mut T, id: &str) {
        t.a.on_engine_event(Event::Playing { catalog_id: id.into(), position: 0.0, duration: 180.0, first_audio_ms: Some(5) });
    }

    #[test]
    fn a_station_plays_refills_before_the_queue_runs_out_and_autoplay_stays_out_of_the_way() {
        let mut t = T::new(View::Radio, 120);
        t.take_asked();
        let autoplay_asked = Rc::new(RefCell::new(0usize));
        let count = autoplay_asked.clone();
        t.a.set_autoplay_source(move |_| *count.borrow_mut() += 1);
        t.a.play_station(station("ra.1", false));
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.1".into())]);
        assert!(t.sent().is_empty(), "what plays plays on until the songs come");
        // A stale answer for another station is ignored.
        t.stations("ra.other", vec![song("x1")]);
        assert!(t.a.queue().is_empty());
        t.stations("ra.1", vec![song("r1"), song("r2"), song("r3"), song("r4")]);
        assert_eq!(t.queue_ids(), ["r1", "r2", "r3", "r4"], "the queue is the station's");
        assert_eq!(t.cur(), "r1");
        assert_eq!(t.a.station_name(), Some("Station ra.1"));
        assert_eq!(t.sent()[0], Command::Play { catalog_id: "r1".into(), position: None });
        playing(&mut t, "r1");
        assert!(t.take_asked().is_empty(), "three still to come");
        t.ch('n');
        playing(&mut t, "r2");
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.1".into())], "two left: more are asked for");
        t.ch('n');
        playing(&mut t, "r3");
        assert!(t.take_asked().is_empty(), "never twice while one is on its way");
        t.stations("ra.1", vec![song("r4"), song("r5"), song("r6")]);
        assert_eq!(t.queue_ids(), ["r1", "r2", "r3", "r4", "r5", "r6"], "r4 was queued already");
        // On to the last song, and its end: Autoplay was never asked, the station refilled.
        for id in ["r4", "r5", "r6"] {
            if t.cur() != id {
                t.ch('n');
            }
            playing(&mut t, id);
        }
        let asked = t.take_asked();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert_eq!(*autoplay_asked.borrow(), 0, "Autoplay stays out of a station's way");
        assert!(t.a.queue().entries().iter().all(|e| !e.autoplay));
    }

    #[test]
    fn a_late_refill_resumes_playback_and_playing_something_else_ends_the_station() {
        let mut t = T::home(120);
        t.a.play_station(station("ra.1", false));
        t.take_asked();
        t.stations("ra.1", vec![song("r1")]);
        playing(&mut t, "r1");
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.1".into())], "one song: more at once");
        // It ends before the answer comes: playback stops, and the answer starts it again.
        t.a.on_engine_event(Event::Ended { catalog_id: "r1".into() });
        assert_eq!(t.a.player().state, PlayState::Stopped);
        t.sent();
        t.stations("ra.1", vec![song("r2"), song("r3"), song("r4"), song("r5")]);
        assert_eq!(t.cur(), "r2");
        assert_eq!(t.sent()[0], Command::Play { catalog_id: "r2".into(), position: None });
        // The user plays something else: the station is over.
        t.key(KeyCode::Enter);
        assert_eq!(t.cur(), "s1");
        assert!(t.a.pages.station.is_none());
        assert_eq!(t.a.station_name(), None);
    }

    #[test]
    fn a_station_with_nothing_to_play_says_so_and_refills_stop_after_empty_answers() {
        let mut t = T::home(120);
        t.a.play_station(station("ra.1", false));
        t.stations("ra.1", Vec::new());
        assert!(t.a.pages.station.is_none());
        assert_eq!(t.a.status(), Some("Station ra.1 has nothing to play right now"));
        // A station that dries up: asked once per song, then given up on.
        t.a.play_station(station("ra.2", false));
        t.take_asked();
        t.stations("ra.2", vec![song("q1"), song("q2"), song("q3"), song("q4"), song("q5")]);
        let ids = ["q1", "q2", "q3", "q4", "q5"];
        let mut asks = 0;
        for (n, id) in ids.iter().enumerate() {
            if n > 0 {
                t.ch('n');
            }
            playing(&mut t, id);
            playing(&mut t, id);
            let asked = t.take_asked();
            assert!(asked.len() <= 1, "at most once per song: {asked:?}");
            if !asked.is_empty() {
                asks += 1;
                t.stations("ra.2", Vec::new());
            }
        }
        assert_eq!(asks, STATION_DRY_LIMIT as usize);
        assert!(t.a.pages.station.is_none(), "given up on after {STATION_DRY_LIMIT} empty answers");
    }

    #[test]
    fn no_station_songs_are_asked_for_while_no_song_can_play() {
        let mut t = T::home(120);
        t.a.play_station(station("ra.1", false));
        t.take_asked();
        t.stations("ra.1", vec![song("r1"), song("r2"), song("r3"), song("r4")]);
        assert!(t.take_asked().is_empty(), "three still to come");
        t.a.on_engine_event(Event::Error { catalog_id: None, message: "refused".into(), fatal: true });
        assert!(t.a.player.halted);
        t.a.queue.jump(3);
        t.a.maybe_station_refill();
        t.ch('j');
        assert!(t.take_asked().is_empty(), "halted: nothing is asked by itself");
        t.a.player.halted = false;
        t.a.maybe_station_refill();
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.1".into())]);
    }

    #[test]
    fn a_station_that_ran_out_asks_again_after_an_empty_answer_until_it_gives_up() {
        let mut t = T::home(120);
        t.a.play_station(station("ra.1", false));
        t.take_asked();
        t.stations("ra.1", vec![song("r1")]);
        playing(&mut t, "r1");
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.1".into())], "one song: more at once");
        t.a.on_engine_event(Event::Ended { catalog_id: "r1".into() });
        assert_eq!(t.a.player().state, PlayState::Stopped);
        assert!(t.take_asked().is_empty(), "one request is on its way");
        // A short outage: the worker says why, then answers with nothing. Nothing plays and no
        // event would come, so the station asks again at once.
        t.n.send(Update::Status(format!("{STATION_FAILED}offline")));
        t.stations("ra.1", Vec::new());
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.1".into())], "asked again");
        assert_eq!(t.a.station_name(), Some("Station ra.1"), "still the station");
        assert_eq!(t.a.status(), Some("Station ra.1: offline"), "why, under the station's name");
        // The network is back: playback resumes by itself.
        t.sent();
        t.stations("ra.1", vec![song("r2"), song("r3"), song("r4"), song("r5")]);
        assert_eq!(t.cur(), "r2");
        assert_eq!(t.sent()[0], Command::Play { catalog_id: "r2".into(), position: None });

        // A station whose songs run dry after it ran out: asked again after each empty answer,
        // then given up on, and the now-playing bar no longer names it.
        t.a.play_station(station("ra.2", false));
        t.take_asked();
        t.stations("ra.2", vec![song("q1")]);
        playing(&mut t, "q1");
        assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.2".into())]);
        t.a.on_engine_event(Event::Ended { catalog_id: "q1".into() });
        for n in 1..STATION_DRY_LIMIT {
            t.stations("ra.2", Vec::new());
            assert_eq!(t.take_asked(), [BrowseRequest::StationTracks("ra.2".into())], "empty answer {n}: asked again");
            assert!(t.a.pages.station.is_some());
        }
        t.stations("ra.2", Vec::new());
        assert!(t.take_asked().is_empty(), "no more asking");
        assert!(t.a.pages.station.is_none(), "given up on after {STATION_DRY_LIMIT} empty answers");
        assert_eq!(t.a.station_name(), None);
        assert_eq!(t.a.status(), Some("Station ra.2: Apple Music sent no more songs for now"));
    }

    #[test]
    fn a_station_that_cannot_start_says_why() {
        let mut t = T::home(120);
        t.a.play_station(station("ra.1", false));
        t.n.send(Update::Status(format!("{STATION_FAILED}not signed in")));
        t.stations("ra.1", Vec::new());
        assert!(t.a.pages.station.is_none());
        assert_eq!(t.a.status(), Some("Station ra.1 could not start: not signed in"));
    }

    #[test]
    fn an_action_that_changed_the_library_brings_the_librarys_pages_up_to_date() {
        let artists = |names: &[&str]| {
            let items = names.iter().map(|n| Item::Artist(Artist { name: n.to_string(), ..Artist::default() })).collect();
            Page { title: "Artists".into(), shelves: vec![shelf("Artists", items)], ..Page::default() }
        };
        let done = |t: &mut T, library_changed: bool| {
            t.n.send(Update::ActionDone { message: "Done".into(), library_changed });
            t.a.poll_inbox();
        };
        let mut t = T::new(View::Artists, 120);
        assert_eq!(t.take_asked(), [page(ARTISTS)]);
        t.answer(ARTISTS, Ok(artists(&["Local Band"])));
        t.ch('1');
        assert_eq!(t.take_asked(), [page(HOME)]);
        t.answer(HOME, Ok(home()));
        // Elsewhere when the action finishes: the worker forgets its copy, and the page is
        // asked for again when shown (the old one stays on screen until the fresh one comes).
        done(&mut t, true);
        assert_eq!(t.take_asked(), [BrowseRequest::Forget(LIBRARY.into())], "nothing fetched while not shown");
        t.ch('7');
        assert_eq!(t.take_asked(), [page(ARTISTS)], "fetched afresh when shown");
        assert!(t.page().refreshing && t.page().load == Load::Ready);
        t.answer(ARTISTS, Ok(artists(&["Local Band", "New Band"])));
        assert_eq!(t.page().page.shelves[0].items.len(), 2);
        // On screen when it finishes: fetched at once.
        done(&mut t, true);
        assert_eq!(t.take_asked(), [BrowseRequest::Forget(LIBRARY.into()), page(ARTISTS)]);
        t.answer(ARTISTS, Ok(artists(&["New Band"])));
        assert_eq!(t.page().page.shelves[0].items.len(), 1);
        // An action that changed nothing leaves them be.
        done(&mut t, false);
        t.ch('1');
        t.ch('7');
        assert!(t.take_asked().is_empty(), "fresh: shown as it is");
    }

    #[test]
    fn without_apple_music_a_page_says_so_and_r_is_repeat() {
        let mut a = App::new(catalog(), RecordingEngine::default(), Saved { view: View::Home, ..Saved::default() });
        a.resize(120, 30);
        assert_eq!(a.shown_page().map(|p| p.load.clone()), Some(Load::Failed(NOT_CONNECTED.into())));
        let repeat = a.queue().repeat();
        a.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_ne!(a.queue().repeat(), repeat, "nothing to retry: r is repeat");
        let area = ratatui::layout::Rect::new(0, 0, 120, 30);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        crate::ui::draw(&mut buf, area, &a);
        let text: String = (0..30).map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n").collect();
        assert!(text.contains(NOT_CONNECTED), "{text}");
        assert!(!text.contains("r to retry"), "{text}");
    }

    // ---- the largest plausible page ----

    fn huge() -> Page {
        let shelves = (0..30)
            .map(|s| {
                let items = (0..50)
                    .map(|i| match (s + i) % 5 {
                        0 => Item::Song(song(&format!("s{s}.{i}"))),
                        1 => Item::Album(album(&format!("a{s}.{i}"))),
                        2 => Item::Playlist(Playlist { name: format!("List {s}.{i}"), catalog_id: Some(format!("pl.{s}.{i}")), ..Playlist::default() }),
                        3 => Item::Artist(Artist { name: format!("Artist {s}.{i}"), catalog_id: Some(format!("ar{s}.{i}")), ..Artist::default() }),
                        _ => Item::Station(station(&format!("ra.{s}.{i}"), i % 2 == 0)),
                    })
                    .collect();
                shelf(&format!("Shelf {s}"), items)
            })
            .collect();
        let notes = "Made-up notes that run long enough to wrap over several lines. ".repeat(20);
        Page { title: "Huge".into(), subtitle: "Thirty shelves of fifty".into(), notes, shelves }
    }

    #[test]
    fn the_largest_plausible_page_navigates_and_draws_without_errors() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        for (w, h) in [(200u16, 60u16), (100, 30), (80, 24), (40, 12)] {
            let mut t = T::new(View::Home, w);
            t.a.resize(w, h);
            t.answer(HOME, Ok(huge()));
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let keys = [KeyCode::Down, KeyCode::Right, KeyCode::Right, KeyCode::PageDown, KeyCode::Left, KeyCode::Up, KeyCode::PageUp, KeyCode::End, KeyCode::Home];
            let (body, width) = (t.a.page_rows(), t.a.page_width());
            for step in 0..600 {
                t.key(keys[step % keys.len()]);
                if step % 7 == 0 {
                    t.key(KeyCode::Down);
                }
                let p = t.page();
                assert!(p.sel < p.blocks.len());
                let placed = p.place(p.top, body, width);
                assert!(placed.iter().any(|x| x.block == p.sel), "the selected shelf is on screen: {placed:?}");
                if let Some(s) = p.selected_shelf() {
                    let pos = p.shelf_pos[s];
                    assert!(pos.item < 50 && pos.left <= pos.item && pos.item < pos.left + cards_fit(width), "{pos:?}");
                }
                if step % 50 == 0 {
                    term.draw(|f| crate::ui::render(f, &t.a)).unwrap();
                }
            }
            // Every shelf, every card.
            t.ch('g');
            for s in 0..30 {
                for _ in 0..49 {
                    t.key(KeyCode::Right);
                }
                assert_eq!(t.page().shelf_pos[s].item, 49);
                term.draw(|f| crate::ui::render(f, &t.a)).unwrap();
                t.key(KeyCode::Down);
            }
            assert_eq!(t.page().sel, 29);
            assert!(t.sent().is_empty(), "moving around plays nothing");
        }
    }

    #[test]
    fn budget_the_largest_plausible_page_moves_and_draws_within_50ms_a_key() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut t = T::new(View::Home, 200);
        t.a.resize(200, 60);
        t.answer(HOME, Ok(huge()));
        let mut term = Terminal::new(TestBackend::new(200, 60)).unwrap();
        let mut worst = Duration::ZERO;
        for step in 0..400 {
            let code = [KeyCode::Down, KeyCode::Right, KeyCode::PageDown, KeyCode::Left, KeyCode::PageUp, KeyCode::End][step % 6];
            let started = Instant::now();
            t.key(code);
            term.draw(|f| crate::ui::render(f, &t.a)).unwrap();
            worst = worst.max(started.elapsed());
        }
        assert!(worst < Duration::from_millis(50), "the slowest key and frame took {worst:?}");
    }

    // ---- pure helpers ----

    #[test]
    fn wrap_keeps_words_cuts_long_ones_and_ends_with_an_ellipsis() {
        assert_eq!(wrap("one two three four", 9, 5), ["one two", "three", "four"]);
        assert_eq!(wrap("abcdefghijkl", 5, 5), ["abcde", "fghij", "kl"]);
        assert_eq!(wrap("a b c d e f g h", 3, 2), ["a b", "c…"]);
        assert_eq!(wrap("first\n\nsecond", 20, 3), ["first", "second"]);
        assert!(wrap("", 10, 3).is_empty());
        assert!(wrap("x", 10, 0).is_empty());
        let long = "word ".repeat(100_000);
        assert_eq!(wrap(&long, 30, 3).len(), 3, "reads only as far as it needs");
    }

    #[test]
    fn place_and_fit_keep_the_selection_whole_on_screen() {
        let mut p = PageView::remote("artist:1", "");
        p.apply(Page { subtitle: "Sub".into(), notes: "Note".into(), shelves: (0..6).map(|i| shelf(&format!("S{i}"), vec![Item::Song(song("x"))])).collect(), ..Page::default() }, Instant::now());
        let (h, w) = (10, 80);
        assert_eq!(p.header_h(w), 3, "subtitle, one line of notes, a blank row");
        let placed = p.place(0, h, w);
        assert_eq!(placed[0], Placed { block: 0, y: 3, h: 4, clipped: false });
        assert_eq!(placed[1], Placed { block: 1, y: 7, h: 3, clipped: true });
        p.sel = 1;
        p.fit(h, w);
        assert_eq!(p.top, 1, "the header and the first shelf scroll away");
        p.sel = 5;
        p.fit(h, w);
        assert_eq!(p.top, 4);
        p.first();
        p.fit(h, w);
        assert_eq!((p.sel, p.top), (0, 0));
    }

    #[test]
    fn shelf_left_follows_the_selected_card() {
        assert_eq!(shelf_left(ShelfPos { item: 0, left: 0 }, 10, 3), 0);
        assert_eq!(shelf_left(ShelfPos { item: 5, left: 0 }, 10, 3), 3);
        assert_eq!(shelf_left(ShelfPos { item: 2, left: 5 }, 10, 3), 2);
        assert_eq!(shelf_left(ShelfPos { item: 9, left: 9 }, 10, 3), 7);
        assert_eq!(shelf_left(ShelfPos { item: 3, left: 0 }, 0, 3), 0);
    }
}
