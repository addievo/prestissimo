//! The sidebar, as the web app has it (PARITY UI track): Home, New, Radio and Search, then the
//! Library (Recently Added, Artists, Albums, Songs, Made for You), then the Playlists (all of
//! them, then each library playlist), then the Queue, and Settings at the bottom. It shows on the left of a terminal at least
//! [`MIN_WIDTH`] columns wide unless the user turned it off (`b`, saved); Tab moves the focus
//! between it and the content, and while it has the focus Up, Down and Enter work in it.
//!
//! What it does with Enter lives with the app (crate::pages) and its drawing with the pages'
//! (crate::ui's pages_ui); this is its rows and its cursor.

use crate::app::{Cursor, Nav, View};
use prestissimo_apple::Playlist;

/// Columns the sidebar takes (its border included).
pub const WIDTH: u16 = 24;
/// The narrowest terminal that shows it.
pub const MIN_WIDTH: u16 = 100;

/// One row of the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A section heading ("Library"); never selected.
    Heading(&'static str),
    View(View),
    /// A library playlist: an index into [`Sidebar::playlists`].
    Playlist(usize),
    /// A blank row; never selected.
    Gap,
    /// Settings (also `,` from anywhere): the app's own screen, not a view.
    Settings,
}

/// The rows above the playlists.
const TOP: [Entry; 12] = [
    Entry::View(View::Home),
    Entry::View(View::New),
    Entry::View(View::Radio),
    Entry::View(View::Search),
    Entry::Heading("Library"),
    Entry::View(View::RecentlyAdded),
    Entry::View(View::Artists),
    Entry::View(View::Albums),
    Entry::View(View::Songs),
    Entry::View(View::MadeForYou),
    Entry::Heading("Playlists"),
    Entry::View(View::Playlists),
];

/// The rows below the playlists: the Queue, then Settings at the bottom.
const BOTTOM: [Entry; 4] = [Entry::Gap, Entry::View(View::Queue), Entry::Gap, Entry::Settings];

#[derive(Debug)]
pub struct Sidebar {
    /// The user's choice (`b`); it shows when the terminal is wide enough too.
    pub on: bool,
    pub focused: bool,
    pub cursor: Cursor,
    /// The library's playlists, as the sidebar lists them.
    pub playlists: Vec<Playlist>,
}

impl Sidebar {
    pub fn new(on: bool) -> Self {
        Sidebar { on, focused: false, cursor: Cursor::default(), playlists: Vec::new() }
    }

    /// Whether it shows on a terminal `width` columns wide.
    pub fn shown_at(&self, width: u16) -> bool {
        self.on && width >= MIN_WIDTH
    }

    pub fn len(&self) -> usize {
        TOP.len() + self.playlists.len() + BOTTOM.len()
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn entry(&self, i: usize) -> Option<Entry> {
        if let Some(e) = TOP.get(i) {
            return Some(*e);
        }
        let j = i - TOP.len();
        if j < self.playlists.len() {
            return Some(Entry::Playlist(j));
        }
        BOTTOM.get(j - self.playlists.len()).copied()
    }

    /// What a row says.
    pub fn label(&self, e: Entry) -> &str {
        match e {
            Entry::Heading(t) => t,
            Entry::View(View::Playlists) => "All Playlists",
            Entry::View(v) => v.title(),
            Entry::Playlist(i) => self.playlists.get(i).map_or("", |p| p.name.as_str()),
            Entry::Gap => "",
            Entry::Settings => "Settings",
        }
    }

    fn selectable(&self, i: usize) -> bool {
        matches!(self.entry(i), Some(Entry::View(_) | Entry::Playlist(_) | Entry::Settings))
    }

    /// The row of Settings (the last one).
    pub fn settings_row(&self) -> usize {
        self.len() - 1
    }

    /// The row of a view.
    pub fn row_of(&self, view: View) -> usize {
        (0..self.len()).find(|&i| self.entry(i) == Some(Entry::View(view))).unwrap_or(0)
    }

    /// The row of playlist `i`.
    pub fn playlist_row(&self, i: usize) -> usize {
        TOP.len() + i
    }

    /// Moves the cursor, stepping over headings and blank rows in the direction of travel.
    pub fn step(&mut self, nav: Nav, rows: usize) {
        let len = self.len();
        self.cursor.step(nav, len, rows);
        let down = matches!(nav, Nav::Down | Nav::PageDown | Nav::Top);
        self.off_heading(down, rows);
    }

    /// Puts the cursor on row `i` (where the user is) and keeps it in view.
    pub fn point_at(&mut self, i: usize, rows: usize) {
        self.cursor.selected = i;
        self.fit(rows);
    }

    /// Keeps the cursor on a row that can be chosen, in view in `rows` rows.
    pub fn fit(&mut self, rows: usize) {
        let len = self.len();
        self.cursor.fit(len, rows);
        self.off_heading(true, rows);
    }

    fn off_heading(&mut self, down: bool, rows: usize) {
        let at = self.cursor.selected;
        if self.selectable(at) {
            return;
        }
        let len = self.len();
        let below = (at + 1..len).find(|&i| self.selectable(i));
        let above = (0..at).rev().find(|&i| self.selectable(i));
        if let Some(to) = if down { below.or(above) } else { above.or(below) } {
            self.cursor.selected = to;
            self.cursor.fit(len, rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(n: usize) -> Sidebar {
        let mut s = Sidebar::new(true);
        s.playlists = (0..n).map(|i| Playlist { name: format!("List {i}"), ..Playlist::default() }).collect();
        s
    }

    #[test]
    fn rows_follow_the_web_apps_order_and_headings_are_stepped_over() {
        let mut s = with(2);
        let labels: Vec<&str> = (0..s.len()).map(|i| s.label(s.entry(i).unwrap())).collect();
        assert_eq!(
            labels,
            [
                "Home",
                "New",
                "Radio",
                "Search",
                "Library",
                "Recently Added",
                "Artists",
                "Albums",
                "Songs",
                "Made for You",
                "Playlists",
                "All Playlists",
                "List 0",
                "List 1",
                "",
                "Queue",
                "",
                "Settings"
            ]
        );
        s.point_at(3, 20);
        s.step(Nav::Down, 20);
        assert_eq!(s.entry(s.cursor.selected), Some(Entry::View(View::RecentlyAdded)));
        s.step(Nav::Up, 20);
        assert_eq!(s.entry(s.cursor.selected), Some(Entry::View(View::Search)));
        s.step(Nav::Bottom, 20);
        assert_eq!(s.entry(s.cursor.selected), Some(Entry::Settings), "Settings is at the bottom");
        assert_eq!(s.settings_row(), s.cursor.selected);
        s.step(Nav::Up, 20);
        assert_eq!(s.entry(s.cursor.selected), Some(Entry::View(View::Queue)), "over the blank row");
        s.step(Nav::Up, 20);
        assert_eq!(s.entry(s.cursor.selected), Some(Entry::Playlist(1)), "over the blank row");
        assert_eq!(s.row_of(View::Queue), s.len() - 3);
        assert_eq!(s.playlist_row(0), 12);
    }

    #[test]
    fn a_long_list_of_playlists_scrolls_with_the_cursor() {
        let mut s = with(500);
        s.step(Nav::Bottom, 10);
        assert_eq!(s.cursor.selected, s.len() - 1);
        assert!(s.cursor.top + 10 > s.cursor.selected && s.cursor.top <= s.cursor.selected);
        s.playlists.truncate(1);
        s.fit(10);
        assert!(s.cursor.selected < s.len());
        assert!(s.selectable(s.cursor.selected));
        assert!(!Sidebar::new(true).shown_at(99) && Sidebar::new(true).shown_at(100) && !Sidebar::new(false).shown_at(200));
    }
}
