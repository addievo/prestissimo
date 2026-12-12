//! Drawing a page (PARITY UI track): its breadcrumb on the title row, then its body: the
//! subtitle and notes while it is scrolled to its top, then its blocks where
//! [`PageView::place`] puts them (the app scrolls with the same layout, so what it keeps in view
//! is what is drawn). A shelf is its header (title, a rule, how many) and a row of item cards
//! (name, then artist, curator or kind), with marks when more are off either side; a track list
//! is the Play/Shuffle action line, the column headings and the songs. The sidebar and the
//! station's name in the now-playing bar draw here too. Only what is on screen is touched.
//!
//! A child module of crate::ui (declared there), so it draws with that module's helpers.

use super::{centered, hline, put, put_right, scrollbar, showing, song_headings, song_rows, width, Current, ACCENT, ACTIONS, DIM, MUTED, SELECTED_BG, WARN};
use crate::app::pages::{cards_fit, shelf_left, Block, Load, PageView, CARD_W, NOT_CONNECTED};
use crate::app::{App, Cursor, PlayState};
use crate::catalog::Catalog;
use crate::engine::EngineLink;
use crate::sidebar::Entry;
use prestissimo_apple::browse::Item;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};

/// What the now-playing bar says in place of the duration while a live broadcast plays.
pub const LIVE: &str = "LIVE";

/// What a card says: its name, and under it the artist, the curator or what it is.
pub fn item_lines(item: &Item) -> (&str, &str) {
    match item {
        Item::Song(s) => (&s.name, &s.artist),
        Item::Album(a) => (&a.name, &a.artist),
        Item::Playlist(p) => (&p.name, p.curator.as_deref().filter(|c| !c.trim().is_empty()).unwrap_or("Playlist")),
        Item::Artist(a) => (&a.name, "Artist"),
        Item::Station(s) if s.live => (&s.name, "Live radio"),
        Item::Station(s) => (&s.name, if s.subtitle.trim().is_empty() { "Station" } else { &s.subtitle }),
        Item::Category(c) => (&c.name, "Category"),
        Item::Show(s) => (&s.name, if !s.subtitle.trim().is_empty() { &s.subtitle } else if s.episode { "Episode" } else { "Radio show" }),
    }
}

/// The title row: where the page is ("Home", "Songs › Artist › Album"), and on the right how its
/// loading goes.
pub(crate) fn title<C: Catalog, E: EngineLink>(buf: &mut Buffer, r: Rect, app: &App<C, E>, page: &PageView) {
    let heading = Style::new().add_modifier(Modifier::BOLD);
    let muted = Style::new().fg(MUTED);
    let note = if page.refreshing {
        "Updating..."
    } else if page.load == Load::Loading {
        "Loading..."
    } else {
        ""
    };
    let right = r.right().saturating_sub(1);
    let note_w = width(note) as u16;
    let end = right.saturating_sub(note_w + 2).max(r.x + 1);
    let room = |x: u16| end.saturating_sub(x);
    let stack = &app.pages.stack;
    let mut x = r.x + 1;
    if stack.is_empty() {
        put(buf, x, r.y, app.view.title(), room(x), heading);
    } else {
        x = put(buf, x, r.y, app.view.title(), room(x), muted);
        // The last two pages, the ones before them as an ellipsis.
        let skip = stack.len().saturating_sub(2);
        if skip > 0 {
            x = put(buf, x, r.y, " › …", room(x), muted);
        }
        for (i, p) in stack.iter().enumerate().skip(skip) {
            x = put(buf, x, r.y, " › ", room(x), muted);
            let name = if p.title().trim().is_empty() { "…" } else { p.title() };
            x = put(buf, x, r.y, name, room(x), if i + 1 == stack.len() { heading } else { muted });
        }
    }
    put_right(buf, right, r.y, note, r.x + 1, muted);
}

/// The page's body in `area`.
pub(crate) fn body<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>, page: &PageView) {
    if area.height == 0 || area.width < 8 {
        return;
    }
    match &page.load {
        Load::Loading => {
            centered(buf, area, "Loading...", Style::new().fg(DIM));
            return;
        }
        Load::Failed(why) => {
            // Without Apple Music (the demo) there is nothing to retry.
            let line = if why == NOT_CONNECTED {
                format!("Could not load this page ({why})")
            } else {
                format!("Could not load this page ({why}): r to retry")
            };
            centered(buf, area, &line, Style::new().fg(WARN));
            return;
        }
        Load::Ready => {}
    }
    let (w, h) = (area.width as usize, area.height as usize);
    let mut y = area.y;
    if page.top == 0 {
        let (sub, notes) = page.header_lines(w);
        if let Some(sub) = sub {
            put(buf, area.x + 2, y, &sub, area.width.saturating_sub(4), Style::new().fg(MUTED));
            y += 1;
        }
        for line in &notes {
            if y >= area.bottom() {
                break;
            }
            put(buf, area.x + 2, y, line, area.width.saturating_sub(4), Style::new());
            y += 1;
        }
    }
    if page.blocks.is_empty() {
        let rest = Rect { y: (y + 1).min(area.bottom()), height: area.bottom().saturating_sub(y + 1), ..area };
        centered(buf, rest, "Nothing here yet", Style::new().fg(DIM));
        return;
    }
    for p in page.place(page.top, h, w) {
        let r = Rect::new(area.x, area.y + p.y as u16, area.width, p.h as u16);
        let selected = p.block == page.sel && !app.sidebar.focused;
        match page.blocks[p.block] {
            Block::Link => link(buf, r, page, selected),
            Block::Shelf(s) => shelf(buf, r, page, s, selected, app),
            Block::Tracks => tracks(buf, r, page, selected, app),
            Block::List(s) => list(buf, r, page, s, selected),
        }
    }
}

fn link(buf: &mut Buffer, r: Rect, page: &PageView, selected: bool) {
    let Some((label, _)) = &page.link else { return };
    if r.height == 0 {
        return;
    }
    if selected {
        buf.set_style(Rect { height: 1, ..r }, Style::new().bg(SELECTED_BG));
    }
    let style = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
    let right = r.right().saturating_sub(1);
    let x = put(buf, r.x + 2, r.y, label, right.saturating_sub(r.x + 4), style);
    put(buf, x, r.y, " ›", right.saturating_sub(x), style);
}

fn shelf<C: Catalog, E: EngineLink>(buf: &mut Buffer, r: Rect, page: &PageView, s: usize, selected: bool, app: &App<C, E>) {
    let Some(sh) = page.page.shelves.get(s) else { return };
    if r.height == 0 {
        return;
    }
    let n = sh.items.len();
    let pos = page.shelf_pos.get(s).copied().unwrap_or_default();
    let right = r.right().saturating_sub(1);
    let title_style = if selected { Style::new().fg(ACCENT).add_modifier(Modifier::BOLD) } else { Style::new().add_modifier(Modifier::BOLD) };
    let x = put(buf, r.x + 2, r.y, &sh.title, right.saturating_sub(r.x + 2), title_style);
    let count = if selected { format!("{} of {n}", pos.item.min(n.saturating_sub(1)) + 1) } else { n.to_string() };
    let count_x = put_right(buf, right, r.y, &count, x + 2, Style::new().fg(MUTED));
    if count_x > x + 3 {
        hline(buf, x + 1, r.y, count_x - x - 2, "─", Style::new().fg(DIM));
    }
    if r.height < 2 || n == 0 {
        return;
    }
    let cards = cards_fit(r.width as usize);
    let left = shelf_left(pos, n, cards);
    let current = app.queue.current().and_then(|s| s.catalog_id.as_deref());
    let active = app.player.state != PlayState::Stopped;
    let text_w = (CARD_W - 2) as u16;
    for (j, i) in (left..(left + cards).min(n)).enumerate() {
        let cx = r.x + 2 + (j * CARD_W) as u16;
        let item = &sh.items[i];
        let on = selected && i == pos.item;
        if on {
            buf.set_style(Rect::new(cx - 1, r.y + 1, text_w + 2, (r.height - 1).min(2)), Style::new().bg(SELECTED_BG));
        }
        let playing = active && matches!(item, Item::Song(song) if song.catalog_id.is_some() && song.catalog_id.as_deref() == current);
        let (name, second) = item_lines(item);
        let name_style = if on {
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else if playing {
            Style::new().fg(ACCENT)
        } else {
            Style::new()
        };
        put(buf, cx, r.y + 1, name, text_w, name_style);
        if r.height >= 3 {
            put(buf, cx, r.y + 2, second, text_w, Style::new().fg(MUTED));
        }
    }
    let marks = Style::new().fg(MUTED).add_modifier(Modifier::BOLD);
    if left > 0 {
        put(buf, r.x, r.y + 1, "‹", 1, marks);
    }
    if left + cards < n {
        put(buf, r.x + 1 + (cards * CARD_W) as u16, r.y + 1, "›", 1, marks);
    }
}

fn tracks<C: Catalog, E: EngineLink>(buf: &mut Buffer, r: Rect, page: &PageView, selected: bool, app: &App<C, E>) {
    if r.height == 0 {
        return;
    }
    let style = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
    put(buf, r.x + 3, r.y, ACTIONS, r.right().saturating_sub(r.x + 4), style);
    if r.height < 2 {
        return;
    }
    song_headings(buf, Rect { y: r.y + 1, height: 1, ..r });
    let rows = Rect { y: r.y + 2, height: r.height - 2, ..r };
    let c = page.tracks_cursor;
    // Only the selected block shows its selection.
    let cursor = if selected { showing(c, rows.height as usize) } else { Cursor { selected: usize::MAX, top: c.top } };
    let current = Current::Id(app.queue.current().and_then(|s| s.catalog_id.as_deref()));
    song_rows(buf, rows, page.tracks.len(), cursor, |i| page.tracks.get(i).map(|s| &**s), current, app.player.state);
}

fn list(buf: &mut Buffer, r: Rect, page: &PageView, s: usize, selected: bool) {
    let Some(sh) = page.page.shelves.get(s) else { return };
    if r.height == 0 {
        return;
    }
    put(buf, r.x + 3, r.y, &sh.title, r.width.saturating_sub(4), Style::new().fg(DIM).add_modifier(Modifier::BOLD));
    let rows = Rect { y: r.y + 1, height: r.height - 1, ..r };
    let n = sh.items.len();
    let c = if selected { showing(page.list_cursor, rows.height as usize) } else { Cursor { selected: usize::MAX, top: page.list_cursor.top } };
    let end = c.top.saturating_add(rows.height as usize).min(n);
    for (row, i) in (c.top..end).enumerate() {
        let y = rows.y + row as u16;
        if i == c.selected {
            buf.set_style(Rect::new(rows.x, y, rows.width, 1), Style::new().bg(SELECTED_BG));
        }
        let (name, _) = item_lines(&sh.items[i]);
        put(buf, rows.x + 3, y, name, rows.width.saturating_sub(5), Style::new());
    }
    scrollbar(buf, rows, n, c.top);
}

/// The station playing, in the now-playing bar: "station" and its name, ending at `right`
/// (exclusive), when there is room for it after `min_x`. Returns where it starts (or `right`).
pub(super) fn station_label(buf: &mut Buffer, right: u16, y: u16, min_x: u16, name: &str) -> u16 {
    const WORD: &str = "station ";
    let name_w = (width(name) as u16).min(32);
    let start = right.saturating_sub(name_w + 2 + WORD.len() as u16);
    if start < min_x + 24 {
        return right;
    }
    let x = put(buf, start, y, WORD, WORD.len() as u16, Style::new().fg(MUTED));
    put(buf, x, y, name, name_w, Style::new().fg(ACCENT));
    start
}

/// The sidebar in `area` (its border on the right edge). Only the visible rows are touched.
pub(super) fn sidebar<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let sb = &app.sidebar;
    let border = area.right() - 1;
    for y in area.y..area.bottom() {
        buf[(border, y)].set_symbol("│").set_style(Style::new().fg(DIM));
    }
    let inner = area.width - 1;
    let rows = area.height as usize;
    let len = sb.len();
    // The app fits the cursor to these rows; still, never draw past the end.
    let mut top = sb.cursor.top.min(len.saturating_sub(rows));
    if sb.cursor.selected >= top + rows {
        top = sb.cursor.selected + 1 - rows;
    }
    let current = app.sidebar_current();
    let end = (top + rows).min(len);
    for (n, i) in (top..end).enumerate() {
        let y = area.y + n as u16;
        let Some(e) = sb.entry(i) else { continue };
        match e {
            Entry::Gap => {}
            Entry::Heading(t) => {
                put(buf, area.x + 1, y, t, inner.saturating_sub(1), Style::new().fg(DIM).add_modifier(Modifier::BOLD));
            }
            Entry::View(_) | Entry::Playlist(_) | Entry::Settings => {
                if sb.focused && i == sb.cursor.selected {
                    buf.set_style(Rect::new(area.x, y, inner, 1), Style::new().bg(SELECTED_BG));
                }
                let style = if i == current {
                    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else if matches!(e, Entry::Playlist(_)) {
                    Style::new().fg(MUTED)
                } else {
                    Style::new()
                };
                put(buf, area.x + 2, y, sb.label(e), inner.saturating_sub(3), style);
            }
        }
    }
}
