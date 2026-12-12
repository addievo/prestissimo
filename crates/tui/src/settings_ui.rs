//! Drawing Settings (SETTINGS track, see crate::app::settings): its title row, its page of
//! sections (each item's name on the left and where it stands on the right, the selected one
//! marked), the line under the page that says what the selected item does, and the boxes over
//! the screen: every key (`?`), and the question before signing out or unlinking claude.ai.
//!
//! A child module of crate::ui (declared there), so it draws with the helpers there. Only the
//! rows on screen are touched.

use super::{hline, put, put_right, scrollbar, ACCENT, DIM, MUTED, SELECTED_BG, WARN};
use crate::app::pages::wrap;
use crate::app::settings::{Confirm, Row, Tone, KEYS, ROWS, VERSION};
use crate::app::App;
use crate::catalog::Catalog;
use crate::engine::EngineLink;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

const GOOD: Color = Color::Green;
/// The widest box.
const MAX_W: u16 = 76;

/// The title row: "Settings", and the version on the right.
pub(super) fn title<C: Catalog, E: EngineLink>(buf: &mut Buffer, r: Rect, _app: &App<C, E>) {
    let x = put(buf, r.x + 1, r.y, "Settings", r.width.saturating_sub(1), Style::new().add_modifier(Modifier::BOLD));
    let version = format!("Prestissimo {VERSION}");
    put_right(buf, r.right().saturating_sub(1), r.y, &version, x + 2, Style::new().fg(MUTED));
}

fn tone_style(tone: Tone) -> Style {
    match tone {
        Tone::On => Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        Tone::Off | Tone::Muted => Style::new().fg(MUTED),
        Tone::Choice => Style::new().fg(ACCENT),
        Tone::Plain => Style::new(),
        Tone::Good => Style::new().fg(GOOD),
        Tone::Warn => Style::new().fg(WARN),
        Tone::Action => Style::new().fg(DIM),
    }
}

/// The page in `area` (the view's body): its rows from the first one shown, then, on the last
/// line, what the selected item does.
pub(super) fn body<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>) {
    if area.height == 0 || area.width < 12 {
        return;
    }
    let list = Rect { height: area.height.saturating_sub(1), ..area };
    let s = app.settings();
    let (h, len) = (list.height as usize, ROWS.len());
    // The app keeps the selection in view; still, never draw past the end or without it.
    let mut top = s.cursor.top.min(len.saturating_sub(h));
    if h > 0 && s.cursor.selected >= top + h {
        top = s.cursor.selected + 1 - h;
    }
    top = top.min(s.cursor.selected);
    let right = area.right().saturating_sub(1);
    let label_x = area.x + 3;
    let label_w = (area.width / 2).clamp(18, 36).min(area.width.saturating_sub(8));
    let value_x = label_x + label_w;
    let accent = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
    for (n, i) in (top..(top + h).min(len)).enumerate() {
        let y = list.y + n as u16;
        match ROWS[i] {
            Row::Gap => {}
            Row::Header(section) => {
                let x = put(buf, area.x + 1, y, section.title(), right.saturating_sub(area.x + 1), accent);
                if right > x + 2 {
                    hline(buf, x + 1, y, right - x - 1, "─", Style::new().fg(DIM));
                }
            }
            Row::Item(item) => {
                let selected = i == s.cursor.selected;
                if selected {
                    buf.set_style(Rect::new(area.x, y, area.width, 1), Style::new().bg(SELECTED_BG));
                    put(buf, area.x + 1, y, "›", 1, accent);
                }
                let label_style = if !item.selectable() {
                    Style::new().fg(MUTED)
                } else if selected {
                    accent
                } else {
                    Style::new()
                };
                put(buf, label_x, y, item.label(), label_w.saturating_sub(1), label_style);
                let (value, tone) = app.settings_value(item);
                let shown = if selected && tone == Tone::Choice { format!("‹ {value} ›") } else { value };
                let end = put(buf, value_x, y, &shown, right.saturating_sub(value_x), tone_style(tone));
                if selected && tone == Tone::Action && shown.is_empty() {
                    put_right(buf, right, y, "enter", end, Style::new().fg(DIM));
                }
            }
        }
    }
    scrollbar(buf, list, len, top);
    let about = app.settings_about();
    put(buf, area.x + 1, area.bottom() - 1, &about, area.width.saturating_sub(2), Style::new().fg(DIM));
}

/// The keys overlay or Settings' question over the screen; None when neither is open.
pub(super) fn overlay<C: Catalog, E: EngineLink>(buf: &mut Buffer, area: Rect, app: &App<C, E>) -> Option<Option<Position>> {
    let s = app.settings();
    if let Some(scroll) = s.keys {
        keys(buf, area, app.rows(), scroll);
        return Some(None);
    }
    if let Some(question) = s.confirm {
        confirm(buf, area, question);
        return Some(None);
    }
    None
}

/// A box of `w` by `h` cells centred over `area` (clipped to it), cleared, with a border, `title`
/// on its top edge and `keys` on its bottom edge. Returns the inside (a cell of padding left and
/// right).
fn panel(buf: &mut Buffer, area: Rect, w: u16, h: u16, title: &str, keys: &str) -> Rect {
    let (w, h) = (w.min(area.width), h.min(area.height));
    let r = Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h);
    for y in r.top()..r.bottom() {
        for x in r.left()..r.right() {
            buf[(x, y)].reset();
        }
    }
    if w < 6 || h < 3 {
        return Rect::new(r.x, r.y, 0, 0);
    }
    let edge = Style::new().fg(MUTED);
    let (right, bottom) = (r.right() - 1, r.bottom() - 1);
    hline(buf, r.x + 1, r.y, w - 2, "─", edge);
    hline(buf, r.x + 1, bottom, w - 2, "─", edge);
    for y in r.y + 1..bottom {
        buf[(r.x, y)].set_symbol("│").set_style(edge);
        buf[(right, y)].set_symbol("│").set_style(edge);
    }
    for (x, y, corner) in [(r.x, r.y, "┌"), (right, r.y, "┐"), (r.x, bottom, "└"), (right, bottom, "┘")] {
        buf[(x, y)].set_symbol(corner).set_style(edge);
    }
    let x = put(buf, r.x + 1, r.y, " ", w - 2, edge);
    let x = put(buf, x, r.y, title, right.saturating_sub(x + 1), Style::new().fg(ACCENT).add_modifier(Modifier::BOLD));
    put(buf, x, r.y, " ", right.saturating_sub(x), edge);
    if !keys.is_empty() {
        let x = put(buf, r.x + 1, bottom, " ", w - 2, edge);
        let x = put(buf, x, bottom, keys, right.saturating_sub(x + 1), Style::new().fg(DIM));
        put(buf, x, bottom, " ", right.saturating_sub(x), edge);
    }
    Rect::new(r.x + 2, r.y + 1, w - 4, h - 2)
}

/// Every key, `rows` lines at a time from `scroll`: headings, then each key and what it does.
fn keys(buf: &mut Buffer, area: Rect, rows: usize, scroll: usize) {
    let visible = rows.max(1);
    let w = area.width.saturating_sub(4).min(MAX_W);
    let h = (visible + 2).min(area.height as usize) as u16;
    let hint = if KEYS.len() > visible { "↑↓ scroll · esc close" } else { "esc close" };
    let inner = panel(buf, area, w, h, "Keys", hint);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let shown = inner.height as usize;
    let top = scroll.min(KEYS.len().saturating_sub(shown));
    let key_w = 24.min(inner.width / 2);
    for (n, (k, what)) in KEYS.iter().skip(top).take(shown).enumerate() {
        let y = inner.y + n as u16;
        if k.is_empty() {
            put(buf, inner.x, y, what, inner.width, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD));
        } else {
            put(buf, inner.x + 1, y, k, key_w.saturating_sub(2), Style::new().add_modifier(Modifier::BOLD));
            put(buf, inner.x + 1 + key_w, y, what, inner.width.saturating_sub(1 + key_w), Style::new());
        }
    }
    if KEYS.len() > shown {
        scrollbar(buf, Rect { x: inner.x + 1, width: inner.width, ..inner }, KEYS.len(), top);
    }
}

/// The question before signing out or unlinking claude.ai: only `y` answers it.
fn confirm(buf: &mut Buffer, area: Rect, question: Confirm) {
    let (title, ask, note, keys) = match question {
        Confirm::SignOut => (
            "Sign out",
            "Sign out of Apple Music?",
            "The saved sign-in and the sign-in window's data are deleted and playback stops. Apple's sign-in window comes back when you next play.",
            "y sign out · esc keep it",
        ),
        Confirm::Unlink(_) => (
            "Unlink claude.ai",
            "Unlink claude.ai from this PC?",
            "Every AI client connected through your relay is signed out. The relay stays in your Cloudflare account.",
            "y unlink · esc keep it",
        ),
    };
    let w = area.width.saturating_sub(4).min(60);
    let text_w = w.saturating_sub(4) as usize;
    let lines = wrap(note, text_w.max(10), 5);
    let h = (2 + 2 + lines.len()) as u16;
    let inner = panel(buf, area, w, h, title, keys);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    put(buf, inner.x, inner.y, ask, inner.width, Style::new().add_modifier(Modifier::BOLD));
    for (n, line) in lines.iter().enumerate() {
        let y = inner.y + 2 + n as u16;
        if y >= inner.bottom() {
            break;
        }
        put(buf, inner.x, y, line, inner.width, Style::new().fg(MUTED));
    }
}
