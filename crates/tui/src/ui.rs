//! Drawing. One pass straight into the frame buffer per redraw, touching only the visible rows of
//! any list (a 50,000-song library draws the same 50-odd rows as a 50-song one), with no heap
//! formatting per row.
//!
//! Layout, top to bottom: tabs, title or search box, column headings, the list (with the lyrics
//! pane on its right when shown), a rule, now playing, progress, status.

use crate::app::{playable, App, CatalogState, Cursor, PlayState, SearchState, View};
use crate::catalog::Catalog;
use crate::engine::EngineLink;
use crate::queue::Repeat;
use prestissimo_apple::Song;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::Frame;
use std::fmt::Write as _;

/// The actions menu's boxes and the Favourite hearts (PARITY ACTIONS track): a child module, so
/// it draws with the helpers here.
#[path = "actions_ui.rs"]
mod actions_ui;

/// Apple Music's pages of shelves and the sidebar (PARITY UI track): a child module, so it draws
/// with the helpers here.
#[path = "pages_ui.rs"]
mod pages_ui;

/// Tabs, title or search box, column headings.
pub const HEADER_ROWS: u16 = 3;
/// Rule, now playing, progress, status.
pub const FOOTER_ROWS: u16 = 4;

/// List rows visible in a terminal this tall.
pub fn list_rows(height: u16) -> usize {
    height.saturating_sub(HEADER_ROWS + FOOTER_ROWS) as usize
}

const ACCENT: Color = Color::Rgb(250, 45, 85);
const MUTED: Color = Color::Gray;
const DIM: Color = Color::DarkGray;
const SELECTED_BG: Color = Color::Rgb(46, 46, 58);
const WARN: Color = Color::Yellow;

pub fn render<C: Catalog, E: EngineLink>(frame: &mut Frame, app: &App<C, E>) {
    let area = frame.area();
    if let Some(at) = draw(frame.buffer_mut(), area, app) {
        frame.set_cursor_position(at);
    }
}

/// Draws everything into `buf`; returns where the text cursor goes (in the focused search box).
pub fn draw<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>) -> Option<Position> {
    if area.width == 0 || area.height == 0 {
        // Nothing fits, not even the hint (some terminals report 0 rows while resizing).
        return None;
    }
    if area.width < 24 || area.height < HEADER_ROWS + FOOTER_ROWS + 1 {
        put(buf, area.x, area.y, "prestissimo: enlarge the window", area.width, Style::new().fg(ACCENT));
        return None;
    }
    let rows = list_rows(area.height) as u16;
    // Song rows and the now-playing bar read the Favourite hearts from this, for this frame.
    let _hearts = actions_ui::Hearts::lend(app);
    tabs(buf, Rect::new(area.x, area.y, area.width, 1), app);
    // Below the tabs: the sidebar on the left of a wide enough terminal (b turns it off), then
    // the view: its title or search box, then its list or page.
    let mut main = Rect::new(area.x, area.y + 1, area.width, rows + 2);
    if app.sidebar.shown_at(area.width) {
        let w = crate::sidebar::WIDTH.min(area.width / 2);
        pages_ui::sidebar(buf, Rect { width: w, ..main }, app);
        main = Rect { x: main.x + w, width: main.width - w, ..main };
    }
    let page = app.shown_page();
    let cursor = match page {
        Some(p) => {
            pages_ui::title(buf, Rect { height: 1, ..main }, app, p);
            None
        }
        None => title(buf, Rect { height: 1, ..main }, app),
    };
    let body = Rect { y: main.y + 1, height: rows + 1, ..main };
    if app.show_lyrics {
        if body.width >= 70 {
            let lw = body.width * 2 / 5;
            content(buf, Rect { width: body.width - lw, ..body }, app);
            lyrics(buf, Rect { x: body.x + body.width - lw, width: lw, ..body }, app);
        } else {
            lyrics(buf, body, app);
        }
    } else {
        content(buf, body, app);
    }
    footer(buf, Rect::new(area.x, area.y + area.height - FOOTER_ROWS, area.width, FOOTER_ROWS), app);
    // An open actions menu or dialog goes over everything (and has the text cursor, if any).
    if let Some(at) = actions_ui::overlay(buf, area, app) {
        return at;
    }
    cursor
}

// ---- small helpers ----

/// A short string formatted on the stack.
struct StackStr {
    buf: [u8; 64],
    len: usize,
}

impl StackStr {
    fn new() -> Self {
        StackStr { buf: [0; 64], len: 0 }
    }
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl std::fmt::Write for StackStr {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let b = s.as_bytes();
        if self.len + b.len() > self.buf.len() {
            return Err(std::fmt::Error);
        }
        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
        self.len += b.len();
        Ok(())
    }
}

fn clock(secs: f64) -> StackStr {
    let t = if secs.is_finite() && secs > 0.0 { secs as u64 } else { 0 };
    let mut s = StackStr::new();
    let _ = if t >= 3600 {
        write!(s, "{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
    } else {
        write!(s, "{}:{:02}", t / 60, t % 60)
    };
    s
}

fn thousands(n: usize) -> StackStr {
    let mut digits = StackStr::new();
    let _ = write!(digits, "{n}");
    let d = digits.as_str();
    let mut s = StackStr::new();
    for (i, c) in d.char_indices() {
        if i > 0 && (d.len() - i) % 3 == 0 {
            let _ = s.write_char(',');
        }
        let _ = s.write_char(c);
    }
    s
}

fn width(s: &str) -> usize {
    Span::raw(s).width()
}

/// Writes `s` in at most `max` cells, ending with an ellipsis when cut; returns the next x.
fn put(buf: &mut Buffer, x: u16, y: u16, s: &str, max: u16, style: Style) -> u16 {
    if max == 0 || s.is_empty() {
        return x;
    }
    // A UTF-8 string is never wider than its byte length, so short strings skip the width scan.
    if s.len() <= max as usize || width(s) <= max as usize {
        return buf.set_stringn(x, y, s, max as usize, style).0;
    }
    let (end, _) = buf.set_stringn(x, y, s, max as usize - 1, style);
    buf.set_stringn(end, y, "…", 1, style).0
}

/// Writes `s` so it ends at `right` (exclusive); returns its start x.
fn put_right(buf: &mut Buffer, right: u16, y: u16, s: &str, min_x: u16, style: Style) -> u16 {
    let w = width(s) as u16;
    let x = right.saturating_sub(w).max(min_x);
    put(buf, x, y, s, right.saturating_sub(x), style);
    x
}

fn hline(buf: &mut Buffer, x: u16, y: u16, w: u16, symbol: &str, style: Style) {
    for cx in x..x + w {
        buf[(cx, y)].set_symbol(symbol).set_style(style);
    }
}

fn centered(buf: &mut Buffer, area: Rect, text: &str, style: Style) {
    if area.height == 0 {
        return;
    }
    let w = (width(text) as u16).min(area.width);
    let x = area.x + (area.width - w) / 2;
    put(buf, x, area.y + area.height / 3, text, area.width, style);
}

fn state_symbol(state: PlayState) -> &'static str {
    match state {
        PlayState::Playing => "▶",
        PlayState::Paused => "‖",
        PlayState::Loading => "…",
        PlayState::Stopped => "■",
    }
}

// ---- header ----

fn tabs<C: Catalog, E: EngineLink>(buf: &mut Buffer, r: Rect, app: &App<C, E>) {
    const BRAND: &str = " prestissimo ";
    // Each tab is "N Title" with a space each side; the name goes first when everything fits,
    // and on a narrow terminal the tabs close up to one space apart.
    let labels: u16 = View::ALL.iter().map(|v| 2 + width(v.title()) as u16).sum();
    let n = View::ALL.len() as u16;
    let (brand, trail) = if width(BRAND) as u16 + 1 + labels + 2 * n <= r.width {
        (true, 1)
    } else if labels + 2 * n <= r.width {
        (false, 1)
    } else {
        (false, 0)
    };
    let mut x = r.x;
    if brand {
        x = put(buf, r.x, r.y, BRAND, r.width, Style::new().fg(Color::Black).bg(ACCENT).add_modifier(Modifier::BOLD)) + 1;
    }
    for (i, v) in View::ALL.iter().enumerate() {
        let style = if *v == app.view {
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::new().fg(MUTED)
        };
        let mut label = StackStr::new();
        let _ = write!(label, "{} {}", i + 1, v.title());
        x = put(buf, x + 1, r.y, label.as_str(), r.right().saturating_sub(x + 1), style) + trail;
    }
}

/// The view's list, or the page shown (see [`pages_ui`]).
fn content<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>) {
    match app.shown_page() {
        Some(p) => pages_ui::body(buf, area, app, p),
        None => list(buf, area, app),
    }
}

fn title<C: Catalog, E: EngineLink>(buf: &mut Buffer, r: Rect, app: &App<C, E>) -> Option<Position> {
    let heading = Style::new().add_modifier(Modifier::BOLD);
    let muted = Style::new().fg(MUTED);
    let count_line = |buf: &mut Buffer, name: &str, n: usize, unit: &str| {
        let x = put(buf, r.x + 1, r.y, name, r.width, heading);
        let mut s = StackStr::new();
        let _ = write!(s, "  {} {unit}", thousands(n).as_str());
        put(buf, x, r.y, s.as_str(), r.right().saturating_sub(x), muted);
    };
    match app.view {
        View::Search => {
            let s = &app.search;
            if let Some(a) = &s.album {
                // An album opened from the results: where it came from, as the Albums view says.
                let mut x = put(buf, r.x + 1, r.y, "Search › ", r.width, muted);
                x = put(buf, x, r.y, &a.open.item.name, r.right().saturating_sub(x), heading);
                x = put(buf, x, r.y, " · ", r.right().saturating_sub(x), muted);
                x = put(buf, x, r.y, &a.open.item.artist, r.right().saturating_sub(x), muted);
                if a.from_catalog {
                    put(buf, x, r.y, " · Apple Music", r.right().saturating_sub(x), muted);
                }
                return None;
            }
            let focused = app.search_focused();
            let prompt = if focused { Style::new().fg(ACCENT).add_modifier(Modifier::BOLD) } else { muted };
            let x = put(buf, r.x, r.y, " / ", r.width, prompt);
            let mut count = StackStr::new();
            if !s.query.trim().is_empty() {
                let (n, albums) = (s.results.len(), s.albums.len());
                let _ = match n {
                    0 if albums > 0 => Ok(()),
                    0 if s.catalog_shown() => write!(count, "none in your library "),
                    0 => write!(count, "no matches "),
                    n if n >= crate::app::SEARCH_LIMIT => write!(count, "{}+ songs ", thousands(n).as_str()),
                    1 => write!(count, "1 song "),
                    n => write!(count, "{} songs ", thousands(n).as_str()),
                };
                if albums > 0 {
                    let sep = if n > 0 { "· " } else { "" };
                    let _ = if albums == 1 { write!(count, "{sep}1 album ") } else { write!(count, "{sep}{albums} albums ") };
                }
                let more = s.catalog.songs.len() + s.catalog.albums.len();
                if s.catalog_shown() && more > 0 {
                    let _ = write!(count, "· {more} on Apple Music ");
                }
            }
            let count_x = put_right(buf, r.right(), r.y, count.as_str(), x, muted);
            let room = count_x.saturating_sub(x + 1);
            if s.query.is_empty() {
                let hint = match (focused, app.catalog_search_on()) {
                    (true, true) => "type to search your library and Apple Music",
                    (true, false) => "type to search your library",
                    (false, true) => "press / to search your library and Apple Music",
                    (false, false) => "press / to search your library",
                };
                put(buf, x, r.y, hint, room, Style::new().fg(DIM));
            } else {
                put(buf, x, r.y, &s.query, room, Style::new());
            }
            focused.then(|| Position::new((x + width(&s.query[..s.caret]) as u16).min(r.right() - 1), r.y))
        }
        View::Songs => {
            count_line(buf, "Songs", app.songs.total, "songs");
            None
        }
        View::Albums => {
            match &app.albums.open {
                Some(o) => {
                    let mut x = put(buf, r.x + 1, r.y, "Albums › ", r.width, muted);
                    x = put(buf, x, r.y, &o.item.name, r.right().saturating_sub(x), heading);
                    x = put(buf, x, r.y, " · ", r.right().saturating_sub(x), muted);
                    put(buf, x, r.y, &o.item.artist, r.right().saturating_sub(x), muted);
                }
                None => count_line(buf, "Albums", app.albums.items.len(), "albums"),
            }
            None
        }
        View::Playlists => {
            match &app.playlists.open {
                Some(o) => {
                    let x = put(buf, r.x + 1, r.y, "Playlists › ", r.width, muted);
                    let x = put(buf, x, r.y, &o.item.name, r.right().saturating_sub(x), heading);
                    let mut s = StackStr::new();
                    let _ = write!(s, "  {} songs", thousands(o.songs.len()).as_str());
                    put(buf, x, r.y, s.as_str(), r.right().saturating_sub(x), muted);
                }
                None => count_line(buf, "Playlists", app.playlists.items.len(), "playlists"),
            }
            None
        }
        View::Queue => {
            count_line(buf, "Queue", app.queue.len(), "songs");
            None
        }
        // A page view's page draws its own title (see [`pages_ui`]); this only shows before it
        // exists.
        View::Home | View::New | View::Radio | View::RecentlyAdded | View::MadeForYou | View::Artists => {
            put(buf, r.x + 1, r.y, app.view.title(), r.width.saturating_sub(1), heading);
            None
        }
    }
}

// ---- lists ----

/// Where each column of a song row starts and how wide it is.
struct SongCols {
    title: (u16, u16),
    artist: (u16, u16),
    album: (u16, u16),
    time_right: u16,
}

const MARK_W: u16 = 3;
const TIME_W: u16 = 8;

fn song_cols(x: u16, w: u16) -> SongCols {
    let avail = w.saturating_sub(MARK_W + TIME_W);
    let (t, a, b) = if w >= 80 {
        let t = avail * 2 / 5;
        let a = avail * 3 / 10;
        (t, a, avail - t - a)
    } else if w >= 50 {
        let t = avail * 3 / 5;
        (t, avail - t, 0)
    } else {
        (avail, 0, 0)
    };
    let tx = x + MARK_W;
    SongCols { title: (tx, t), artist: (tx + t, a), album: (tx + t + a, b), time_right: x + w - 2 }
}

/// Which row is the current song: by catalogue id in library lists, by slot in the queue.
#[derive(Clone, Copy)]
enum Current<'a> {
    Id(Option<&'a str>),
    Slot(Option<usize>),
}

fn list<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>) {
    let head = Rect { height: 1, ..area };
    let rows = Rect { y: area.y + 1, height: area.height - 1, ..area };
    let current_id = app.queue.current().and_then(|s| s.catalog_id.as_deref());
    let by_id = Current::Id(current_id);
    let state = app.player.state;
    match app.view {
        View::Search => {
            let s = &app.search;
            if let Some(a) = &s.album {
                // An album opened from the results: its tracks like any opened album, or a word
                // on where they are.
                let o = &a.open;
                if !o.songs.is_empty() {
                    opened_rows(buf, area, o.songs.len(), o.cursor, |i| o.song(i), by_id, state);
                    return;
                }
                song_headings(buf, head);
                let msg = match (&a.loading, a.from_catalog) {
                    (Some(_), _) => "Loading...",
                    (None, true) => "This album could not be loaded from Apple Music",
                    (None, false) => "No songs of this album are in your library",
                };
                centered(buf, rows, msg, Style::new().fg(DIM));
                return;
            }
            song_headings(buf, head);
            if s.row_count() == 0 {
                let msg = match (s.query.trim().is_empty(), app.catalog_search_on()) {
                    (true, true) => "Search your library and Apple Music: press / and type",
                    (true, false) => "Search your library: press / and type",
                    (false, _) => "No songs match",
                };
                centered(buf, rows, msg, Style::new().fg(DIM));
            } else {
                search_rows(buf, rows, s, by_id, state);
            }
        }
        View::Songs => {
            song_headings(buf, head);
            let s = &app.songs;
            if s.total == 0 {
                centered(buf, rows, "Your library is empty", Style::new().fg(DIM));
            } else {
                song_rows(buf, rows, s.total, s.cursor, |i| s.row(i), by_id, state);
            }
        }
        View::Albums => match &app.albums.open {
            Some(o) => opened_rows(buf, area, o.songs.len(), o.cursor, |i| o.song(i), by_id, state),
            None => {
                let c = &app.albums;
                collection_rows(buf, head, rows, ("Album", "Artist", "Year"), c.items.len(), c.cursor, |i| {
                    let a = &c.items[i];
                    (a.name.as_str(), a.artist.as_str(), a.year.map(u32::from), a.track_count)
                });
            }
        },
        View::Playlists => match &app.playlists.open {
            Some(o) => opened_rows(buf, area, o.songs.len(), o.cursor, |i| o.song(i), by_id, state),
            None => {
                let c = &app.playlists;
                collection_rows(buf, head, rows, ("Playlist", "Curator", ""), c.items.len(), c.cursor, |i| {
                    let p = &c.items[i];
                    let by = p.curator.as_deref().or(p.description.as_deref()).unwrap_or("");
                    (p.name.as_str(), by, None, p.track_count)
                });
            }
        },
        View::Queue => {
            song_headings(buf, head);
            let q = &app.queue;
            if q.is_empty() {
                centered(buf, rows, "The queue is empty: Enter plays a list, a adds a song", Style::new().fg(DIM));
            } else {
                queue_rows(buf, rows, q, app.queue_cursor, state, app.autoplay_on());
            }
        }
        // A page view shows its page (see [`content`]).
        View::Home | View::New | View::Radio | View::RecentlyAdded | View::MadeForYou | View::Artists => {
            centered(buf, rows, "Loading...", Style::new().fg(DIM));
        }
    }
}

fn song_headings(buf: &mut Buffer, r: Rect) {
    let style = Style::new().fg(DIM).add_modifier(Modifier::BOLD);
    let c = song_cols(r.x, r.width);
    put(buf, c.title.0, r.y, "Title", c.title.1, style);
    put(buf, c.artist.0, r.y, "Artist", c.artist.1, style);
    put(buf, c.album.0, r.y, "Album", c.album.1, style);
    put_right(buf, c.time_right, r.y, "Time", r.x, style);
}

fn scrollbar(buf: &mut Buffer, r: Rect, len: usize, top: usize) {
    let h = r.height as usize;
    if len <= h || h == 0 {
        return;
    }
    let x = r.right() - 1;
    let thumb = (h * h / len).max(1);
    let start = (top * (h - thumb)) / (len - h).max(1);
    for i in 0..h {
        let (sym, color) = if i >= start && i < start + thumb { ("┃", MUTED) } else { ("│", DIM) };
        buf[(x, r.y + i as u16)].set_symbol(sym).set_style(Style::new().fg(color));
    }
}

fn song_rows<'a>(
    buf: &mut Buffer,
    r: Rect,
    len: usize,
    cursor: Cursor,
    get: impl Fn(usize) -> Option<&'a Song>,
    current: Current<'_>,
    state: PlayState,
) {
    let c = song_cols(r.x, r.width);
    let end = cursor.top.saturating_add(r.height as usize).min(len);
    for (row, i) in (cursor.top..end).enumerate() {
        let y = r.y + row as u16;
        if i == cursor.selected {
            buf.set_style(Rect::new(r.x, y, r.width, 1), Style::new().bg(SELECTED_BG));
        }
        let song = get(i);
        let mark = song.filter(|s| is_current(s, i, current, state)).map(|_| state);
        song_row(buf, &c, r.x, y, song, mark);
    }
    scrollbar(buf, r, len, cursor.top);
}

/// Whether the song on row `i` is the one playing (or paused, or loading).
fn is_current(song: &Song, i: usize, current: Current<'_>, state: PlayState) -> bool {
    state != PlayState::Stopped
        && match current {
            Current::Id(id) => id.is_some() && song.catalog_id.as_deref() == id,
            Current::Slot(pos) => pos == Some(i),
        }
}

/// One song row at `y`; `mark` is the play state when it is the current song. A row not loaded
/// yet shows an ellipsis.
fn song_row(buf: &mut Buffer, c: &SongCols, x: u16, y: u16, song: Option<&Song>, mark: Option<PlayState>) {
    let Some(song) = song else {
        put(buf, c.title.0, y, "…", c.title.1, Style::new().fg(DIM));
        return;
    };
    let (main, side) = if !playable(song) {
        (Style::new().fg(DIM), Style::new().fg(DIM))
    } else if mark.is_some() {
        (Style::new().fg(ACCENT).add_modifier(Modifier::BOLD), Style::new().fg(ACCENT))
    } else {
        (Style::new(), Style::new().fg(MUTED))
    };
    if let Some(state) = mark {
        put(buf, x + 1, y, state_symbol(state), 1, main);
    }
    put(buf, c.title.0, y, &song.name, c.title.1.saturating_sub(1), main);
    put(buf, c.artist.0, y, &song.artist, c.artist.1.saturating_sub(1), side);
    put(buf, c.album.0, y, &song.album, c.album.1.saturating_sub(1), side);
    let time_x = put_right(buf, c.time_right, y, clock(song.duration_ms as f64 / 1000.0).as_str(), x, side);
    // A Favourite: a heart before its time.
    if actions_ui::loved(song) {
        put(buf, time_x.saturating_sub(2).max(x), y, actions_ui::HEART, 1, Style::new().fg(ACCENT));
    }
}

/// The search view's rows: the library results, the "Albums" section (its header row and the
/// library albums), then the Apple Music section (its header row, its songs, then its albums'
/// header and albums), one list under one cursor. Only the visible rows are touched.
fn search_rows(buf: &mut Buffer, r: Rect, s: &SearchState, current: Current<'_>, state: PlayState) {
    use crate::app::SearchRow;
    let c = song_cols(r.x, r.width);
    let len = s.row_count();
    let cursor = s.cursor;
    let end = cursor.top.saturating_add(r.height as usize).min(len);
    let muted = Style::new().fg(MUTED);
    for (row, i) in (cursor.top..end).enumerate() {
        let y = r.y + row as u16;
        let line = Rect::new(r.x, y, r.width, 1);
        let item = s.row(i);
        match item {
            Some(SearchRow::CatalogHeader) => catalog_header(buf, line, &c, s),
            Some(SearchRow::AlbumsHeader) => section_header(buf, line, &c, "Albums", album_count(s.albums.len()).as_str(), muted),
            Some(SearchRow::CatalogAlbumsHeader) => {
                section_header(buf, line, &c, "Albums on Apple Music", album_count(s.catalog.albums.len()).as_str(), muted)
            }
            _ => {
                if i == cursor.selected {
                    buf.set_style(line, Style::new().bg(SELECTED_BG));
                }
                match item {
                    Some(SearchRow::Album(a) | SearchRow::CatalogAlbum(a)) => album_row(buf, &c, r.x, y, a),
                    _ => {
                        let song = s.song_at(i);
                        let mark = song.filter(|s| is_current(s, i, current, state)).map(|_| state);
                        song_row(buf, &c, r.x, y, song, mark);
                    }
                }
            }
        }
    }
    scrollbar(buf, r, len, cursor.top);
}

/// "1 album", "12 albums".
fn album_count(n: usize) -> StackStr {
    let mut s = StackStr::new();
    let _ = if n == 1 { write!(s, "1 album") } else { write!(s, "{} albums", thousands(n).as_str()) };
    s
}

/// One album row of the search view, under the song columns: its name under Title, its artist
/// under Artist, its year under Album and how many songs it has under Time (wider than a time:
/// the other columns stop short of it).
fn album_row(buf: &mut Buffer, c: &SongCols, x: u16, y: u16, album: &prestissimo_apple::Album) {
    let muted = Style::new().fg(MUTED);
    let mut end = c.time_right;
    if let Some(n) = album.track_count.filter(|&n| n > 0) {
        let mut s = StackStr::new();
        let _ = if n == 1 { write!(s, "1 song") } else { write!(s, "{} songs", thousands(n as usize).as_str()) };
        end = put_right(buf, c.time_right, y, s.as_str(), x, muted).saturating_sub(1);
    }
    // A column's width, cut where the song count starts.
    let room = |col: (u16, u16)| col.1.saturating_sub(1).min(end.saturating_sub(col.0));
    put(buf, c.title.0, y, &album.name, room(c.title), Style::new());
    put(buf, c.artist.0, y, &album.artist, room(c.artist), muted);
    if let Some(year) = album.year {
        let mut s = StackStr::new();
        let _ = write!(s, "{year}");
        put(buf, c.album.0, y, s.as_str(), room(c.album), muted);
    }
}

/// A section header of the search view: its title, a note, then a rule to the right edge.
fn section_header(buf: &mut Buffer, r: Rect, c: &SongCols, title: &str, note: &str, note_style: Style) {
    let right = r.right().saturating_sub(1);
    let title_style = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
    let mut x = put(buf, c.title.0, r.y, title, right.saturating_sub(c.title.0), title_style);
    if !note.is_empty() {
        x = put(buf, x + 2, r.y, note, right.saturating_sub(x + 2), note_style);
    }
    if right > x + 2 {
        hline(buf, x + 1, r.y, right - x - 1, "─", Style::new().fg(DIM));
    }
}

/// The Apple Music section's header: its title, then how the search stands (searching, the
/// short reason it failed, or how many songs it found), then a rule to the right edge.
fn catalog_header(buf: &mut Buffer, r: Rect, c: &SongCols, s: &SearchState) {
    let mut found = StackStr::new();
    let (note, style) = match &s.catalog.state {
        CatalogState::Off => ("", Style::new()),
        CatalogState::Pending => ("Searching Apple Music...", Style::new().fg(MUTED)),
        CatalogState::Failed(why) => (why.as_str(), Style::new().fg(WARN)),
        CatalogState::Ready => {
            let (songs, albums) = (s.catalog.songs.len(), s.catalog.albums.len());
            let _ = match (songs, s.catalog.found() + s.catalog.albums_found()) {
                (_, 0) => write!(found, "no matches"),
                (0, _) if albums == 0 => write!(found, "every match is in your library"),
                // Only albums to show: their own header counts them.
                (0, _) if s.catalog.found() == 0 => write!(found, "no songs"),
                (0, _) => write!(found, "every song found is in your library"),
                (1, _) => write!(found, "1 more song"),
                (n, _) => write!(found, "{n} more songs"),
            };
            (found.as_str(), Style::new().fg(MUTED))
        }
    };
    section_header(buf, r, c, "Apple Music", note, style);
}

type CollectionRow<'a> = (&'a str, &'a str, Option<u32>, Option<u32>);

fn collection_rows<'a>(
    buf: &mut Buffer,
    head: Rect,
    r: Rect,
    titles: (&str, &str, &str),
    len: usize,
    cursor: Cursor,
    get: impl Fn(usize) -> CollectionRow<'a>,
) {
    if len == 0 {
        centered(buf, r, "Nothing here yet", Style::new().fg(DIM));
        return;
    }
    let num_w = 8u16;
    let year_w = if titles.2.is_empty() { 0 } else { 6u16 };
    let avail = r.width.saturating_sub(MARK_W + num_w + year_w);
    let name_w = if r.width >= 50 { avail * 11 / 20 } else { avail };
    let by_w = avail - name_w;
    let (nx, bx, yx) = (r.x + MARK_W, r.x + MARK_W + name_w, r.x + MARK_W + name_w + by_w);
    let right = r.x + r.width - 2;
    let hs = Style::new().fg(DIM).add_modifier(Modifier::BOLD);
    put(buf, nx, head.y, titles.0, name_w, hs);
    put(buf, bx, head.y, titles.1, by_w, hs);
    put(buf, yx, head.y, titles.2, year_w, hs);
    put_right(buf, right, head.y, "Songs", r.x, hs);
    let end = cursor.top.saturating_add(r.height as usize).min(len);
    for (row, i) in (cursor.top..end).enumerate() {
        let y = r.y + row as u16;
        if i == cursor.selected {
            buf.set_style(Rect::new(r.x, y, r.width, 1), Style::new().bg(SELECTED_BG));
        }
        let (name, by, year, count) = get(i);
        put(buf, nx, y, name, name_w.saturating_sub(1), Style::new());
        put(buf, bx, y, by, by_w.saturating_sub(1), Style::new().fg(MUTED));
        if let Some(year) = year {
            let mut s = StackStr::new();
            let _ = write!(s, "{year}");
            put(buf, yx, y, s.as_str(), year_w, Style::new().fg(MUTED));
        }
        if let Some(n) = count {
            put_right(buf, right, y, thousands(n as usize).as_str(), r.x, Style::new().fg(MUTED));
        }
    }
    scrollbar(buf, r, len, cursor.top);
}

/// The action line of an opened album or playlist.
pub const ACTIONS: &str = "▶ Play (P)   ⤮ Shuffle (S)";

/// An opened album or playlist in `area` (the list's area, headings row included): its action
/// line ([`ACTIONS`], the keys `P` and `S`), the column headings, then its songs, which get
/// [`crate::app::ACTION_ROWS`] fewer rows than other lists. Any opened list draws through here
/// (an album opened from the search view too).
fn opened_rows<'a>(
    buf: &mut Buffer,
    area: Rect,
    len: usize,
    cursor: Cursor,
    get: impl Fn(usize) -> Option<&'a Song>,
    current: Current<'_>,
    state: PlayState,
) {
    if area.height == 0 {
        return;
    }
    let c = song_cols(area.x, area.width);
    put(buf, c.title.0, area.y, ACTIONS, area.right().saturating_sub(c.title.0 + 1), Style::new().fg(ACCENT).add_modifier(Modifier::BOLD));
    let below = area.height - 1;
    let head = Rect { y: area.y + 1, height: below.min(1), ..area };
    if head.height == 0 {
        return;
    }
    song_headings(buf, head);
    let rows = Rect { y: area.y + 2, height: below - 1, ..area };
    song_rows(buf, rows, len, showing(cursor, rows.height as usize), get, current, state);
}

/// `cursor` with its first row moved, if need be, so the selected row is among `rows` visible
/// ones (a list given fewer rows than its cursor was fitted to still shows its selection).
fn showing(cursor: Cursor, rows: usize) -> Cursor {
    let mut c = cursor;
    if rows > 0 && c.selected >= c.top + rows {
        c.top = c.selected + 1 - rows;
    }
    c
}

/// The queue's rows: its songs in play order, with an "Autoplay" header row above the first song
/// Autoplay added. The cursor counts songs, not rows; the header shifts what is shown so the
/// selected song stays visible. Only the visible rows are touched.
fn queue_rows(buf: &mut Buffer, r: Rect, q: &crate::queue::Queue, cursor: Cursor, state: PlayState, autoplay_on: bool) {
    let current = Current::Slot(q.pos());
    let Some(h) = q.autoplay_start() else {
        song_rows(buf, r, q.len(), cursor, |i| q.get(i), current, state);
        return;
    };
    let c = song_cols(r.x, r.width);
    let height = r.height as usize;
    // Rows: songs before `h` keep their index, the header is row `h`, song `i >= h` is row `i + 1`.
    let len = q.len() + 1;
    let row_of = |i: usize| if i >= h { i + 1 } else { i };
    let selected = row_of(cursor.selected);
    let mut top = if cursor.top > h { cursor.top + 1 } else { cursor.top };
    if height > 0 && selected >= top + height {
        top = selected + 1 - height;
    }
    top = top.min(len.saturating_sub(height));
    let end = top.saturating_add(height).min(len);
    for (n, row) in (top..end).enumerate() {
        let y = r.y + n as u16;
        if row == h {
            autoplay_header(buf, Rect::new(r.x, y, r.width, 1), &c, autoplay_on);
            continue;
        }
        let i = if row > h { row - 1 } else { row };
        if row == selected {
            buf.set_style(Rect::new(r.x, y, r.width, 1), Style::new().bg(SELECTED_BG));
        }
        let song = q.get(i);
        let mark = song.filter(|s| is_current(s, i, current, state)).map(|_| state);
        song_row(buf, &c, r.x, y, song, mark);
    }
    scrollbar(buf, r, len, top);
}

/// The queue's "Autoplay" header: its title, a word on what it is, then a rule to the right edge.
fn autoplay_header(buf: &mut Buffer, r: Rect, c: &SongCols, autoplay_on: bool) {
    let right = r.right().saturating_sub(1);
    let title = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
    let mut x = put(buf, c.title.0, r.y, "Autoplay", right.saturating_sub(c.title.0), title);
    let note = if autoplay_on { "similar songs after your queue · o turns it off" } else { "off: o turns it on" };
    x = put(buf, x + 2, r.y, note, right.saturating_sub(x + 2), Style::new().fg(MUTED));
    if right > x + 2 {
        hline(buf, x + 1, r.y, right - x - 1, "─", Style::new().fg(DIM));
    }
}

/// The key hints in the help bar, in the order shown, each with its rank: when the line does not
/// fit, the highest rank goes first (the later of equal ranks first). `P` and `S` only while an
/// album or playlist is open.
const HINTS: [(&str, u8, bool); 20] = [
    ("/ search", 1, false),
    ("enter play", 0, false),
    ("P play all", 2, true),
    ("S shuffle all", 2, true),
    ("space pause", 1, false),
    ("n/p next/prev", 3, false),
    ("←/→ seek", 6, false),
    ("+/- volume", 5, false),
    ("a add", 4, false),
    ("A next", 6, false),
    ("s shuffle queue", 4, false),
    ("r repeat", 7, false),
    ("o autoplay", 8, false),
    ("l lyrics", 7, false),
    (". more", 4, false),
    ("m mute", 8, false),
    ("1-9 views", 9, false),
    ("tab sidebar", 9, false),
    ("b sidebar", 9, false),
    ("q quit", 3, false),
];

/// The seek hint's place in [`HINTS`]; on a shelf the arrows move along it instead, and the hint
/// says so (as wide, so the same hints fit).
const SEEK_HINT: usize = 6;
const MOVE_HINT: &str = "←/→ move";

/// The help bar's text for a line `max` cells wide: the hints that fit, lowest-value ones dropped
/// first, two spaces apart.
pub fn hint_line(list_open: bool, max: usize) -> String {
    hint_line_with(list_open, false, max)
}

/// [`hint_line`], and `on_shelf` when a page's shelf is selected (the arrows move along it).
pub fn hint_line_with(list_open: bool, on_shelf: bool, max: usize) -> String {
    const GAP: usize = 2;
    let mut shown: Vec<usize> = (0..HINTS.len()).filter(|&i| list_open || !HINTS[i].2).collect();
    let total = |shown: &[usize]| shown.iter().map(|&i| width(HINTS[i].0)).sum::<usize>() + GAP * shown.len().saturating_sub(1);
    while shown.len() > 1 && total(&shown) > max {
        // The highest rank; among equals, the one furthest right.
        if let Some(k) = (0..shown.len()).max_by_key(|&k| (HINTS[shown[k]].1, k)) {
            shown.remove(k);
        }
    }
    let mut line = String::with_capacity(200);
    for (n, &i) in shown.iter().enumerate() {
        if n > 0 {
            line.push_str("  ");
        }
        line.push_str(if on_shelf && i == SEEK_HINT { MOVE_HINT } else { HINTS[i].0 });
    }
    line
}

// ---- lyrics ----

fn lyrics<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>) {
    for y in area.y..area.bottom() {
        buf[(area.x, y)].set_symbol("│").set_style(Style::new().fg(DIM));
    }
    let inner = Rect::new(area.x + 2, area.y, area.width.saturating_sub(3), area.height);
    put(buf, inner.x, inner.y, "Lyrics", inner.width, Style::new().fg(DIM).add_modifier(Modifier::BOLD));
    let body = Rect { y: inner.y + 1, height: inner.height.saturating_sub(1), ..inner };
    let dim = Style::new().fg(DIM);
    let Some(l) = app.current_lyrics() else {
        let msg = if app.queue.current().is_some() { "Lyrics will appear here" } else { "Play a song to see its lyrics" };
        centered(buf, body, msg, dim);
        return;
    };
    if l.lines.is_empty() {
        centered(buf, body, "No lyrics for this song", dim);
        return;
    }
    let synced = l.lines[0].start_ms.is_some();
    let now_ms = (app.player.shown.max(0.0) * 1000.0) as u32;
    let current = synced.then(|| l.lines.partition_point(|x| x.start_ms.unwrap_or(0) <= now_ms).checked_sub(1)).flatten();
    let first = current.map_or(0, |c| c.saturating_sub(body.height as usize / 3));
    for (row, (i, line)) in l.lines.iter().enumerate().skip(first).take(body.height as usize).enumerate() {
        let style = if Some(i) == current {
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else if synced {
            Style::new().fg(MUTED)
        } else {
            Style::new()
        };
        put(buf, body.x, body.y + row as u16, &line.text, body.width, style);
    }
}

// ---- footer ----

fn footer<C: Catalog, E: EngineLink>(buf: &mut Buffer, r: Rect, app: &App<C, E>) {
    let muted = Style::new().fg(MUTED);
    let dim = Style::new().fg(DIM);
    hline(buf, r.x, r.y, r.width, "─", dim);
    let p = &app.player;
    let (y1, y2, y3) = (r.y + 1, r.y + 2, r.y + 3);

    // Now playing, with volume, shuffle, Autoplay and repeat on the right.
    let mut right = StackStr::new();
    if app.queue.shuffle() {
        let _ = write!(right, "shuffle  ");
    }
    if app.autoplay_on() {
        let _ = write!(right, "autoplay  ");
    }
    match app.queue.repeat() {
        Repeat::Off => {}
        r => {
            let _ = write!(right, "repeat {}  ", r.label());
        }
    }
    if app.muted() {
        let _ = write!(right, "muted (m) ");
    } else {
        let _ = write!(right, "vol {}% ", app.volume);
    }
    let mut right_x = put_right(buf, r.right(), y1, right.as_str(), r.x, muted);
    // A station playing: its name, before the rest (see [`pages_ui`]).
    if let Some(name) = app.station_name() {
        right_x = pages_ui::station_label(buf, right_x, y1, r.x, name);
    }
    let room = |x: u16| right_x.saturating_sub(x + 2);
    match app.queue.current() {
        None => {
            put(buf, r.x + 1, y1, "Nothing playing", room(r.x + 1), muted);
        }
        Some(song) => {
            let accent = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
            let mut x = put(buf, r.x + 1, y1, state_symbol(p.state), 1, accent) + 1;
            x = put(buf, x, y1, &song.name, room(x), Style::new().add_modifier(Modifier::BOLD));
            if actions_ui::loved(song) {
                x = put(buf, x, y1, " ", room(x), dim);
                x = put(buf, x, y1, actions_ui::HEART, room(x), Style::new().fg(ACCENT));
            }
            if !song.artist.is_empty() {
                x = put(buf, x, y1, " · ", room(x), dim);
                x = put(buf, x, y1, &song.artist, room(x), muted);
            }
            if !song.album.is_empty() {
                x = put(buf, x, y1, " · ", room(x), dim);
                put(buf, x, y1, &song.album, room(x), dim);
            }
        }
    }

    // Progress: elapsed, bar, duration.
    let active = p.state != PlayState::Stopped && app.queue.current().is_some();
    let (shown, total) = if active { (p.shown, p.duration) } else { (0.0, 0.0) };
    let mut left = StackStr::new();
    let _ = write!(left, " {} ", clock(shown).as_str());
    let mut end = StackStr::new();
    let _ = write!(end, " {} ", clock(total).as_str());
    let bx = put(buf, r.x, y2, left.as_str(), r.width, muted);
    let ex = put_right(buf, r.right(), y2, end.as_str(), bx, muted);
    let bw = ex.saturating_sub(bx);
    let filled = if total > 0.0 { ((shown / total).clamp(0.0, 1.0) * bw as f64).round() as u16 } else { 0 };
    hline(buf, bx, y2, filled, "━", Style::new().fg(ACCENT));
    hline(buf, bx + filled, y2, bw - filled, "─", dim);

    // Status: a warning, the last message, or the key hints.
    if p.no_output {
        put(buf, r.x + 1, y3, "No audio output: connect speakers or headphones (playback waits for one)", r.width - 1, Style::new().fg(WARN));
    } else if let Some(msg) = &app.status {
        put(buf, r.x + 1, y3, msg, r.width - 1, Style::new());
    } else if p.state == PlayState::Loading {
        put(buf, r.x + 1, y3, "Loading…", r.width - 1, muted);
    } else {
        let room = r.width - 1;
        put(buf, r.x + 1, y3, &hint_line_with(app.list_open(), app.page_on_shelf(), room as usize), room, dim);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_and_thousands_format_on_the_stack() {
        assert_eq!(clock(0.0).as_str(), "0:00");
        assert_eq!(clock(65.9).as_str(), "1:05");
        assert_eq!(clock(3725.0).as_str(), "1:02:05");
        assert_eq!(clock(f64::NAN).as_str(), "0:00");
        assert_eq!(thousands(0).as_str(), "0");
        assert_eq!(thousands(999).as_str(), "999");
        assert_eq!(thousands(50_000).as_str(), "50,000");
        assert_eq!(thousands(1_234_567).as_str(), "1,234,567");
    }

    #[test]
    fn put_truncates_with_an_ellipsis() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 1));
        let x = put(&mut buf, 0, 0, "abcdefghijkl", 5, Style::new());
        assert_eq!(x, 5);
        let line: String = (0..10).map(|x| buf[(x, 0)].symbol().to_string()).collect();
        assert_eq!(line, "abcd…     ");
    }
}
