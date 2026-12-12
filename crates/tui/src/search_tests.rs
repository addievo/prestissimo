//! Tests of the search view: the catalogue search following the box (one request per query,
//! stale answers ignored), the sections in order and Enter on every kind, albums in search, the
//! library's artists and playlists, the browse categories and the pages they open, an artist
//! page's Play, Shuffle and Favourite, and the largest plausible library. Fakes only: nothing
//! here touches the network.

use super::*;
use crate::actions::{Outcome, Request};
use crate::app::pages::{BrowseRequest, Load};
use crate::catalog::FakeCatalog;
use crate::engine::RecordingEngine;
use crate::inbox::{inbox, Notifier, Update};
use crate::state::Saved;
use crossterm::event::{KeyEvent, KeyModifiers};
use prestissimo_apple::browse::{CategoryKind, Rating};
use prestissimo_protocol::{Command, Event};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

type TestApp = App<FakeCatalog, RecordingEngine>;
type Asked = Rc<RefCell<Vec<String>>>;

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

fn app_with(catalog: FakeCatalog) -> TestApp {
    let mut app = App::new(catalog, RecordingEngine::default(), Saved::default()).with_seed(11);
    app.set_rows(10);
    app.engine_mut().take_sent();
    // Into the search box, as a user starting a search does.
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    app.prepare();
    app
}

fn app(n: usize) -> TestApp {
    app_with(FakeCatalog::new((0..n).map(|i| song(i, true)).collect()))
}

fn key(app: &mut TestApp, code: KeyCode) {
    let mods = match code {
        KeyCode::Char(c) if c.is_ascii_uppercase() => KeyModifiers::SHIFT,
        _ => KeyModifiers::NONE,
    };
    app.handle_key(KeyEvent::new(code, mods));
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

/// Keys of one input batch: no search runs between them.
fn batch(app: &mut TestApp, codes: impl IntoIterator<Item = KeyCode>) {
    for code in codes {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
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

fn queue_ids(a: &TestApp) -> Vec<String> {
    a.queue().entries().iter().map(|e| e.song.catalog_id.clone().unwrap_or_default()).collect()
}

/// What row `i` of the search list is, in short.
fn what(a: &TestApp, i: usize) -> String {
    let id = |o: &Option<String>| o.clone().unwrap_or_default();
    match a.search.row(i) {
        Some(SearchRow::Library(s) | SearchRow::Catalog(s)) => format!("song {}", id(&s.catalog_id)),
        Some(SearchRow::Album(al) | SearchRow::CatalogAlbum(al)) => format!("album {}", al.name),
        Some(SearchRow::Artist(ar) | SearchRow::CatalogArtist(ar)) => format!("artist {}", ar.name),
        Some(SearchRow::Playlist(p) | SearchRow::CatalogPlaylist(p)) => format!("playlist {}", p.name),
        Some(SearchRow::Station(s)) => format!("station {}", s.id),
        Some(SearchRow::Show(s)) => format!("show {}", s.id),
        Some(SearchRow::Top(item)) => format!("top {}", crate::actions::item_name(item)),
        Some(SearchRow::Category(item)) => format!("category {}", crate::actions::item_name(item)),
        Some(SearchRow::Header(s)) => format!("[{}]", header_name(s)),
        None => "none".into(),
    }
}

fn header_name(s: Section) -> String {
    match s {
        Section::Browse(i) => format!("Browse {i}"),
        Section::BrowseStatus => "Browse".into(),
        Section::Top => "Top Results".into(),
        Section::Songs => "Songs".into(),
        Section::Albums => "Albums".into(),
        Section::Artists => "Artists".into(),
        Section::Playlists => "Playlists".into(),
        Section::AppleMusic => "Apple Music".into(),
        Section::CatalogArtists => "Artists on Apple Music".into(),
        Section::CatalogAlbums => "Albums on Apple Music".into(),
        Section::CatalogSongs => "Songs on Apple Music".into(),
        Section::CatalogPlaylists => "Playlists on Apple Music".into(),
        Section::CatalogStations => "Stations on Apple Music".into(),
        Section::CatalogShows => "Radio Shows on Apple Music".into(),
    }
}

fn rows(a: &TestApp) -> Vec<String> {
    (0..a.search.row_count()).map(|i| what(a, i)).collect()
}

fn selected(a: &TestApp) -> String {
    what(a, a.search.cursor.selected)
}

/// Moves the cursor (out of the box: Esc first) onto the row described `target`, with `g` and
/// `j` as a user would.
fn to_row(a: &mut TestApp, target: &str) {
    if a.search_focused() {
        key(a, KeyCode::Esc);
    }
    ch(a, 'g');
    for _ in 0..a.search.row_count() {
        if selected(a) == target {
            return;
        }
        ch(a, 'j');
    }
    assert_eq!(selected(a), target, "{:?}", rows(a));
}

/// A notifier into the app's (real) inbox, and what it asked the catalogue search.
fn hook(a: &mut TestApp) -> (Asked, Notifier) {
    let asked: Asked = Rc::default();
    let log = asked.clone();
    a.set_catalog_search(move |q| log.borrow_mut().push(q));
    let (notifier, inbox) = inbox();
    a.set_inbox(inbox);
    (asked, notifier)
}

fn deliver(a: &mut TestApp, n: &Notifier, query: &str, found: Found) {
    n.send(Update::CatalogResults { query: query.into(), found });
    a.poll_inbox();
}

fn songs_only(songs: Vec<Song>) -> Found {
    Found { songs, ..Found::default() }
}

fn fail(a: &mut TestApp, n: &Notifier, query: &str, message: &str) {
    n.send(Update::CatalogFailed { query: query.into(), message: message.into() });
    a.poll_inbox();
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

fn ids(songs: &[Song]) -> Vec<String> {
    songs.iter().map(|s| s.catalog_id.clone().unwrap_or_default()).collect()
}

fn selected_id(a: &TestApp) -> Option<String> {
    a.search.song_at(a.search.cursor.selected).and_then(|s| s.catalog_id.clone())
}

// ---- the catalogue search follows the box ----

mod catalogue_search {
    use super::*;

    fn hooked(n: usize) -> (TestApp, Asked, Notifier) {
        let mut a = app(n);
        let (asked, notifier) = hook(&mut a);
        (a, asked, notifier)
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
        deliver(&mut a, &n, "song 0", songs_only(apples(3)));
        fail(&mut a, &n, "song 0", "offline");
        assert_eq!(a.catalog_state(), &CatalogState::Pending);
        assert!(a.catalog_results().is_empty());
        assert!(!a.take_dirty(), "a stale answer changes nothing on screen");
        // The current query's answer, whatever its case and spaces.
        deliver(&mut a, &n, " SONG 01 ", songs_only(apples(3)));
        assert_eq!(a.catalog_state(), &CatalogState::Ready);
        assert_eq!(ids(a.catalog_results()), ["a0", "a1", "a2"]);
        assert!(a.take_dirty());
        // The same answer again (the worker's cache) is not news.
        deliver(&mut a, &n, "song 01", songs_only(apples(5)));
        assert_eq!(a.catalog_results().len(), 3);
        assert!(!a.take_dirty());

        // An answer for the query on screen while the box was edited and not yet searched.
        typed(&mut a, "x");
        a.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        deliver(&mut a, &n, "song 01x", songs_only(apples(2)));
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
        deliver(&mut a, &n, "song 01", songs_only(answer));
        assert_eq!(ids(a.catalog_results()), ["a1", "a2", "c25"], "c25 is not among the library results");
        assert_eq!(a.search.catalog.found(), 5);
        // The library reloads (a sync finished): same query, so no new search, and the answer is
        // filtered again against the new results.
        a.invalidate_library();
        a.prepare();
        assert_eq!(asked.borrow().len(), before);
        assert_eq!(a.catalog_state(), &CatalogState::Ready);
        assert_eq!(ids(a.catalog_results()), ["a1", "a2", "c25"]);
    }

    #[test]
    fn the_cursor_moves_through_every_section_as_one_list_and_steps_over_headers() {
        let (mut a, _asked, n) = hooked(30);
        typed(&mut a, "song 01");
        deliver(&mut a, &n, "song 01", songs_only(apples(3)));
        // 11 library rows (0 to 10), the Apple Music header (11), its songs' header (12), 3
        // Apple Music rows (13 to 15).
        assert_eq!(a.search.row_count(), 16);
        assert_eq!(a.search.header_row(), Some(11));
        assert_eq!(what(&a, 12), "[Songs on Apple Music]");
        key(&mut a, KeyCode::Esc);
        for _ in 0..10 {
            ch(&mut a, 'j');
        }
        assert_eq!(selected_id(&a).as_deref(), Some("c19"), "the last library song");
        ch(&mut a, 'j');
        assert_eq!(a.search.cursor.selected, 13, "over both headers");
        assert_eq!(selected_id(&a).as_deref(), Some("a0"));
        ch(&mut a, 'k');
        assert_eq!(selected_id(&a).as_deref(), Some("c19"), "and back over them");
        ch(&mut a, 'G');
        assert_eq!(selected_id(&a).as_deref(), Some("a2"));
        ch(&mut a, 'g');
        assert_eq!(a.search.cursor.selected, 0);
        key(&mut a, KeyCode::PageDown);
        assert_eq!(a.search.cursor.selected, 10);
        key(&mut a, KeyCode::PageDown);
        assert_eq!(a.search.cursor.selected, 15);
        key(&mut a, KeyCode::PageUp);
        assert_eq!(a.search.cursor.selected, 5);
        for _ in 0..3 {
            ch(&mut a, 'k');
        }
        key(&mut a, KeyCode::PageDown); // from row 2 to a header: goes on below it
        assert_eq!(a.search.cursor.selected, 13);

        // Apple Music found nothing more: its header is the last row and End stops above it.
        let (mut b, _asked, n) = hooked(30);
        typed(&mut b, "song 01");
        deliver(&mut b, &n, "song 01", songs_only(vec![song(12, true)]));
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
        deliver(&mut c, &n, "zz top", songs_only(apples(2)));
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
        deliver(&mut a, &n, "song 01", songs_only(apples(5)));
        sent(&mut a);
        // Down from the box: 10 library rows, over the two headers, one more.
        for _ in 0..12 {
            key(&mut a, KeyCode::Down);
        }
        assert!(a.search_focused());
        assert_eq!(selected_id(&a).as_deref(), Some("a1"));
        key(&mut a, KeyCode::Enter);
        assert_eq!(cur(&a), "a1");
        assert_eq!(queue_ids(&a), ["a1", "a2", "a3", "a4"], "the rest of its own section");
        assert_eq!(sent(&mut a), vec![play("a1"), prefetch(&["a2", "a3"])]);
        assert!(!a.search_focused(), "playing a result leaves the box");
        assert_eq!(a.queue().current().unwrap().name, "Apple Song 01");

        // Enter on a library song queues the library results only.
        ch(&mut a, 'g');
        for _ in 0..9 {
            ch(&mut a, 'j');
        }
        key(&mut a, KeyCode::Enter);
        assert_eq!(queue_ids(&a), ["c18", "c19"]);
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
        deliver(&mut a, &n, "zz top", songs_only(apples(3)));
        assert_eq!(sent(&mut a), vec![prefetch(&["a0"])]);
        key(&mut a, KeyCode::Down);
        assert_eq!(sent(&mut a), vec![prefetch(&["a1"])]);
        // With library results above, the cursor stays on them when the answer comes.
        a.handle_key(ctrl('u'));
        typed(&mut a, "song 01");
        sent(&mut a);
        deliver(&mut a, &n, "song 01", songs_only(apples(3)));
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
        deliver(&mut a, &n, "song 01", songs_only(apples(2)));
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
        n.send(Update::LibraryChanged("Library up to date".into()));
        a.poll_inbox();
        a.prepare();
        assert_eq!(asked.borrow().len(), before + 1);
        assert_eq!(asked.borrow().last().map(String::as_str), Some("song 01"));
        assert_eq!(a.catalog_state(), &CatalogState::Pending);
        deliver(&mut a, &n, "song 01", songs_only(apples(2)));
        assert_eq!(a.catalog_state(), &CatalogState::Ready);
        // An answer is kept: another reload asks nothing.
        a.invalidate_library();
        a.prepare();
        assert_eq!(asked.borrow().len(), before + 1);

        // Failed again on a new query: a key that leaves the search the same (a trailing space)
        // asks again too, but a pending search is never asked twice.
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
        // Largest plausible input: the 50,000-song library with a query that fills the library
        // results, then 1,000 answers queued at once (999 for older queries, the last for the
        // current one), 25 songs each, as a slow loop pass could find them.
        let (mut a, asked, n) = hooked(50_000);
        typed(&mut a, "song 1");
        assert_eq!(a.search_results().len(), SEARCH_LIMIT);
        let current = a.search_query().to_string();
        for i in 0..999 {
            let songs = (0..25).map(|j| apple(i * 25 + j)).collect();
            n.send(Update::CatalogResults { query: format!("song 1{i}"), found: songs_only(songs) });
        }
        // The current answer: 25 songs, 10 of them already among the library results.
        let mut last: Vec<Song> = (0..15).map(apple).collect();
        last.extend(a.search_results()[..10].iter().cloned());
        n.send(Update::CatalogResults { query: current.clone(), found: songs_only(last) });
        let t = Instant::now();
        a.poll_inbox();
        let took = t.elapsed();
        assert_eq!(a.catalog_results().len(), 15);
        assert_eq!(a.search.row_count(), SEARCH_LIMIT + 1 + 1 + 15);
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

// ---- every section, in order, and Enter on every kind ----

mod sections {
    use super::*;
    use prestissimo_apple::browse::{Category, Show, Station};

    /// A library of four songs by two artists, a playlist named after one of them, and one
    /// named for the night.
    fn library() -> FakeCatalog {
        let track = |id: &str, name: &str, artist: &str, album: &str, n: u32| Song {
            catalog_id: Some(id.into()),
            library_id: Some(format!("i.{id}")),
            name: name.into(),
            artist: artist.into(),
            album: album.into(),
            album_artist: Some(artist.into()),
            duration_ms: 200_000,
            track_number: Some(n),
            ..Song::default()
        };
        FakeCatalog::new(vec![
            track("h1", "Halo", "Beyonc\u{e9}", "Sasha Fierce", 1),
            track("h2", "Crazy", "Beyonc\u{e9}", "Dangerously", 1),
            track("h3", "Hopp\u{ed}polla", "Sigur R\u{f3}s", "Takk", 1),
            track("h4", "Nights", "Somebody", "Late", 1),
        ])
        .with_playlist(Playlist { name: "Beyonce Forever".into(), ..Playlist::default() }, vec![0, 1])
        .with_playlist(Playlist { name: "Late Nights".into(), ..Playlist::default() }, vec![3])
    }

    fn artist(id: &str, name: &str) -> Artist {
        Artist { catalog_id: Some(id.into()), name: name.into(), ..Artist::default() }
    }

    /// Apple Music's answer for "beyonce": something of every kind.
    fn answer() -> Found {
        let s = |id: &str, name: &str| Song { catalog_id: Some(id.into()), name: name.into(), artist: "Beyonc\u{e9}".into(), duration_ms: 1000, ..Song::default() };
        let album = Album { catalog_id: Some("am1".into()), name: "Lemonade".into(), artist: "Beyonc\u{e9}".into(), ..Album::default() };
        let pl = Playlist { catalog_id: Some("pl.am1".into()), name: "Beyonce Essentials".into(), curator: Some("Apple Music".into()), ..Playlist::default() };
        let station = Station { id: "ra.am1".into(), name: "Beyonce Radio".into(), ..Station::default() };
        let show = Show { id: "show1".into(), name: "The Made Up Show".into(), subtitle: "A. Host".into(), ..Show::default() };
        Found {
            top: vec![Item::Artist(artist("ar1", "Beyonc\u{e9}")), Item::Song(s("t1", "Top Song")), Item::Album(album.clone()), Item::Station(station.clone())],
            songs: vec![s("t1", "Top Song"), s("h1", "Halo"), s("t2", "Other Song")],
            albums: vec![album],
            artists: vec![artist("ar1", "Beyonc\u{e9}")],
            playlists: vec![pl],
            stations: vec![station],
            shows: vec![show],
        }
    }

    /// Searched "beyonce", answered.
    fn answered() -> (TestApp, Notifier, Rc<RefCell<Vec<BrowseRequest>>>, Asked) {
        let mut a = app_with(library());
        let (_asked, n) = hook(&mut a);
        let browsed: Rc<RefCell<Vec<BrowseRequest>>> = Rc::default();
        let log = browsed.clone();
        a.set_browse_source(move |r| log.borrow_mut().push(r));
        let albums: Asked = Rc::default();
        let log = albums.clone();
        a.set_album_fetcher(move |id| log.borrow_mut().push(id));
        typed(&mut a, "beyonc\u{e9}");
        deliver(&mut a, &n, "beyonc\u{e9}", answer());
        browsed.borrow_mut().clear();
        (a, n, browsed, albums)
    }

    const ROWS: [&str; 29] = [
        "[Top Results]",
        "top Beyonc\u{e9}",
        "top Top Song",
        "top Lemonade",
        "top Beyonce Radio",
        "[Songs]",
        "song h2",
        "song h1",
        "[Albums]",
        "album Dangerously",
        "album Sasha Fierce",
        "[Artists]",
        "artist Beyonc\u{e9}",
        "[Playlists]",
        "playlist Beyonce Forever",
        "[Apple Music]",
        "[Artists on Apple Music]",
        "artist Beyonc\u{e9}",
        "[Albums on Apple Music]",
        "album Lemonade",
        "[Songs on Apple Music]",
        "song t1",
        "song t2",
        "[Playlists on Apple Music]",
        "playlist Beyonce Essentials",
        "[Stations on Apple Music]",
        "station ra.am1",
        "[Radio Shows on Apple Music]",
        "show show1",
    ];

    #[test]
    fn top_results_then_the_library_then_apple_music_each_in_the_web_apps_order() {
        let mut a = app_with(library());
        let (_asked, n) = hook(&mut a);
        typed(&mut a, "beyonc\u{e9}");
        // Before Apple Music answers: the library (no header above its songs), then Apple
        // Music's header, waiting. Accents and case aside, artists and playlists by name.
        assert_eq!(
            rows(&a),
            [
                "song h2",
                "song h1",
                "[Albums]",
                "album Dangerously",
                "album Sasha Fierce",
                "[Artists]",
                "artist Beyonc\u{e9}",
                "[Playlists]",
                "playlist Beyonce Forever",
                "[Apple Music]"
            ]
        );
        assert_eq!(selected(&a), "song h2", "the library's best match, under the cursor");
        assert_eq!(a.search_artist_results().len(), 1);
        assert_eq!(a.search_playlist_results().len(), 1, "\"Beyonce Forever\", typed without its accent");
        deliver(&mut a, &n, "beyonc\u{e9}", answer());
        assert_eq!(rows(&a), ROWS, "Halo is listed once (in the library)");
        assert_eq!(
            a.search.sections(),
            [
                Section::Top,
                Section::Songs,
                Section::Albums,
                Section::Artists,
                Section::Playlists,
                Section::AppleMusic,
                Section::CatalogArtists,
                Section::CatalogAlbums,
                Section::CatalogSongs,
                Section::CatalogPlaylists,
                Section::CatalogStations,
                Section::CatalogShows
            ]
        );
        // The answer came above the cursor: it stays on the library's song.
        assert_eq!(selected(&a), "song h2");
        assert_eq!(a.search.cursor.top, 0, "the Top Results show above it");
        // A query that is the library playlist's name finds it, and nothing else of the library.
        a.handle_key(ctrl('u'));
        typed(&mut a, "LATE nig");
        assert_eq!(rows(&a)[..3], ["song h4", "[Playlists]", "playlist Late Nights"]);
    }

    #[test]
    fn enter_plays_songs_opens_albums_artists_playlists_and_shows_and_plays_stations() {
        let (mut a, _n, browsed, albums) = answered();
        let took = |b: &Rc<RefCell<Vec<BrowseRequest>>>| std::mem::take(&mut *b.borrow_mut());

        // A Top Result song: it plays, the Top Results' other songs follow (none here).
        to_row(&mut a, "top Top Song");
        sent(&mut a);
        key(&mut a, KeyCode::Enter);
        assert_eq!(cur(&a), "t1");
        assert_eq!(queue_ids(&a), ["t1"]);
        assert_eq!(sent(&mut a)[0], play("t1"));
        // A Top Result artist: their Apple Music page.
        to_row(&mut a, "top Beyonc\u{e9}");
        key(&mut a, KeyCode::Enter);
        assert_eq!(took(&browsed), [BrowseRequest::Page("artist:ar1".into())]);
        assert_eq!(a.shown_page().map(|p| p.key.as_str()), Some("artist:ar1"));
        key(&mut a, KeyCode::Esc);
        assert!(a.shown_page().is_none(), "Esc returns to the results");
        assert_eq!(selected(&a), "top Beyonc\u{e9}", "where the cursor was");
        // A Top Result album opens in place (an Apple Music album: its tracks are asked for).
        to_row(&mut a, "top Lemonade");
        key(&mut a, KeyCode::Enter);
        assert_eq!(*albums.borrow(), ["am1"]);
        assert!(a.search_album().is_some_and(|al| al.from_catalog));
        key(&mut a, KeyCode::Esc);
        // A Top Result station plays (its first songs are asked for).
        to_row(&mut a, "top Beyonce Radio");
        key(&mut a, KeyCode::Enter);
        assert_eq!(took(&browsed), [BrowseRequest::StationTracks("ra.am1".into())]);

        // A library song: it plays, the rest of the library's songs follow.
        to_row(&mut a, "song h2");
        key(&mut a, KeyCode::Enter);
        assert_eq!(queue_ids(&a), ["h2", "h1"]);
        // A library artist: the library artist view (their songs here, a page of the library).
        to_row(&mut a, "artist Beyonc\u{e9}");
        key(&mut a, KeyCode::Enter);
        let p = a.shown_page().expect("the library artist view");
        assert_eq!((p.key.as_str(), p.title()), ("library:artist:Beyonc\u{e9}", "Beyonc\u{e9}"));
        assert_eq!(p.tracks.len(), 2);
        assert!(took(&browsed).is_empty(), "from the library: nothing asked of Apple Music");
        key(&mut a, KeyCode::Esc);
        // A library playlist: from the library.
        to_row(&mut a, "playlist Beyonce Forever");
        key(&mut a, KeyCode::Enter);
        let p = a.shown_page().expect("the playlist");
        assert!(p.key.starts_with("library:playlist:"), "{}", p.key);
        assert_eq!(p.tracks.len(), 2);
        key(&mut a, KeyCode::Esc);

        // Apple Music: an artist's page, an album in place, a song, a playlist's page, a station,
        // a radio show.
        a.search.cursor.selected = a.search.section_row(Section::CatalogArtists).unwrap() + 1;
        assert_eq!(selected(&a), "artist Beyonc\u{e9}");
        key(&mut a, KeyCode::Enter);
        assert_eq!(took(&browsed), [BrowseRequest::Page("artist:ar1".into())]);
        key(&mut a, KeyCode::Esc);
        to_row(&mut a, "album Lemonade");
        key(&mut a, KeyCode::Enter);
        assert_eq!(*albums.borrow(), ["am1", "am1"]);
        key(&mut a, KeyCode::Esc);
        to_row(&mut a, "song t1");
        key(&mut a, KeyCode::Enter);
        assert_eq!(queue_ids(&a), ["t1", "t2"], "the rest of its own section");
        to_row(&mut a, "playlist Beyonce Essentials");
        key(&mut a, KeyCode::Enter);
        assert_eq!(took(&browsed), [BrowseRequest::Page("playlist:pl.am1".into())]);
        key(&mut a, KeyCode::Esc);
        to_row(&mut a, "station ra.am1");
        key(&mut a, KeyCode::Enter);
        assert_eq!(took(&browsed), [BrowseRequest::StationTracks("ra.am1".into())]);
        to_row(&mut a, "show show1");
        key(&mut a, KeyCode::Enter);
        // What opening a show does is the radio work's; it never plays a song or asks a search.
        assert!(!a.search_focused());
        // A header does nothing.
        a.search.cursor.selected = 0;
        let before = queue_ids(&a);
        sent(&mut a);
        a.activate_search();
        assert_eq!(queue_ids(&a), before);
        assert!(sent(&mut a).is_empty());
    }

    #[test]
    fn enter_from_the_box_on_any_row_leaves_the_box() {
        let (mut a, _n, browsed, _albums) = answered();
        let down_to = |a: &mut TestApp, target: &str| {
            for _ in 0..ROWS.len() {
                if selected(a) == target {
                    break;
                }
                key(a, KeyCode::Down);
            }
            assert_eq!(selected(a), target);
        };
        // Down from the box onto the library's playlist, then Enter: it opens, the box is left.
        assert!(a.search_focused());
        down_to(&mut a, "playlist Beyonce Forever");
        assert!(a.search_focused());
        key(&mut a, KeyCode::Enter);
        assert!(!a.search_focused());
        key(&mut a, KeyCode::Esc);
        // A station played from the box: the box is left too.
        ch(&mut a, '/');
        assert!(a.search_focused());
        down_to(&mut a, "station ra.am1");
        key(&mut a, KeyCode::Enter);
        assert!(!a.search_focused());
        assert!(browsed.borrow().contains(&BrowseRequest::StationTracks("ra.am1".into())));
    }

    #[test]
    fn the_actions_menu_opens_for_every_row_and_a_and_shift_a_add_what_they_can() {
        let (mut a, _n, _browsed, _albums) = answered();
        let (tx, rx) = mpsc::channel::<Outcome>();
        let asked: Rc<RefCell<Vec<Request>>> = Rc::default();
        let log = asked.clone();
        a.set_actions(move |r| log.borrow_mut().push(r), rx);
        let _keep = tx;
        for row in ROWS.iter().filter(|r| !r.starts_with('[')) {
            to_row(&mut a, row);
            ch(&mut a, '.');
            let target = a.action_target().expect("a target");
            assert!(!target.now_playing, "{row}: the row's own item");
            assert_eq!(Some(target.item), a.search.item_at(a.search.cursor.selected), "{row}");
            if a.actions_open() {
                key(&mut a, KeyCode::Esc);
            }
        }
        // An Apple Music artist's menu has Favourite Artist.
        a.search.cursor.selected = a.search.section_row(Section::CatalogArtists).unwrap() + 1;
        ch(&mut a, '.');
        let crate::actions::Mode::Menu(m) = &a.actions.mode else { panic!("a menu") };
        assert_eq!(m.choices[0], crate::actions::Choice::Favourite);
        key(&mut a, KeyCode::Esc);

        // `a`: a song adds itself, a library playlist all of it; an Apple Music playlist or album
        // must be opened first; an artist adds nothing.
        let before = a.queue().len();
        to_row(&mut a, "song h2");
        ch(&mut a, 'a');
        assert_eq!(a.queue().len(), before + 1);
        to_row(&mut a, "playlist Beyonce Forever");
        ch(&mut a, 'a');
        assert_eq!(a.queue().len(), before + 3);
        to_row(&mut a, "top Lemonade");
        ch(&mut a, 'a');
        assert_eq!(a.status(), Some("Open the album (Enter) to add its songs"));
        to_row(&mut a, "artist Beyonc\u{e9}");
        ch(&mut a, 'A');
        assert_eq!(a.queue().len(), before + 3);
    }

    #[test]
    fn categories_open_their_pages_by_kind() {
        let (mut a, _n, browsed, _albums) = answered();
        let cat = |id: &str, kind: CategoryKind| Category { id: id.into(), name: format!("Cat {id}"), kind, artwork: None };
        a.open_item(Item::Category(cat("14", CategoryKind::Genre)));
        assert_eq!(a.shown_page().map(|p| (p.key.as_str(), p.title())), Some(("genre:14", "Cat 14")));
        a.open_item(Item::Category(cat("curator.976", CategoryKind::Room)));
        a.open_item(Item::Category(cat(prestissimo_apple::search::CHARTS_KEY, CategoryKind::Room)));
        assert_eq!(a.shown_page().map(|p| (p.key.as_str(), p.title())), Some((CHARTS, "Charts")));
        assert_eq!(
            *browsed.borrow(),
            [BrowseRequest::Page("genre:14".into()), BrowseRequest::Page("room:curator.976".into()), BrowseRequest::Page(CHARTS.into())]
        );
        assert_eq!(CHARTS, prestissimo_apple::search::CHARTS_KEY, "the charts are one page");
    }
}

// ---- the browse categories (the box empty) ----

mod browse {
    use super::*;
    use prestissimo_apple::browse::Category;

    fn page() -> Page {
        let cat = |id: &str, name: &str, kind: CategoryKind| Item::Category(Category { id: id.into(), name: name.into(), kind, artwork: None });
        Page {
            title: "Browse".into(),
            shelves: vec![
                Shelf { title: "Browse Categories".into(), items: vec![cat("charts", "Charts", CategoryKind::Room), cat("curator.1", "Made Up Chill", CategoryKind::Room)] },
                Shelf { title: "Genres".into(), items: vec![cat("20", "Alternative", CategoryKind::Genre), cat("14", "Pop", CategoryKind::Genre)] },
            ],
            ..Page::default()
        }
    }

    fn with_source() -> (TestApp, Notifier, Rc<RefCell<Vec<BrowseRequest>>>) {
        let mut a = app(10);
        let (n, inbox) = inbox();
        a.set_inbox(inbox);
        let browsed: Rc<RefCell<Vec<BrowseRequest>>> = Rc::default();
        let log = browsed.clone();
        a.set_browse_source(move |r| log.borrow_mut().push(r));
        (a, n, browsed)
    }

    fn arrive(a: &mut TestApp, n: &Notifier, page: Result<Page, String>) {
        n.send(Update::Page { key: LANDING.into(), page });
        a.poll_inbox();
    }

    #[test]
    fn the_empty_box_asks_for_the_categories_once_and_lists_them() {
        let (mut a, n, browsed) = with_source();
        a.prepare();
        assert_eq!(*browsed.borrow(), [BrowseRequest::Page(LANDING.into())], "asked as the view shows them");
        assert_eq!(rows(&a), ["[Browse]"], "a header that says they are loading");
        assert_eq!(a.search.landing.state, LandingState::Loading);
        for _ in 0..100 {
            a.prepare();
            a.poll_inbox();
        }
        assert_eq!(browsed.borrow().len(), 1, "asked once, no polling");
        arrive(&mut a, &n, Ok(page()));
        assert_eq!(rows(&a), ["[Browse 0]", "category Charts", "category Made Up Chill", "[Browse 1]", "category Alternative", "category Pop"]);
        assert_eq!(selected(&a), "category Charts", "the cursor on the first");
        // Typing searches; emptying the box shows them again, without asking again.
        typed(&mut a, "song");
        assert!(rows(&a).iter().all(|r| !r.starts_with("category")));
        a.handle_key(ctrl('u'));
        a.prepare();
        assert_eq!(rows(&a).len(), 6);
        assert_eq!(browsed.borrow().len(), 1);
        // An answer nobody waits for changes nothing.
        a.take_dirty();
        arrive(&mut a, &n, Ok(Page::default()));
        assert_eq!(rows(&a).len(), 6);
    }

    #[test]
    fn enter_opens_a_genre_a_room_or_the_charts() {
        let (mut a, n, browsed) = with_source();
        a.prepare();
        arrive(&mut a, &n, Ok(page()));
        browsed.borrow_mut().clear();
        key(&mut a, KeyCode::Esc);
        for (row, key_) in [("category Charts", CHARTS), ("category Made Up Chill", "room:curator.1"), ("category Pop", "genre:14")] {
            to_row(&mut a, row);
            key(&mut a, KeyCode::Enter);
            assert_eq!(a.shown_page().map(|p| p.key.as_str()), Some(key_), "{row}");
            assert_eq!(browsed.borrow_mut().drain(..).collect::<Vec<_>>(), [BrowseRequest::Page(key_.into())]);
            // The page loads, and Esc comes back to the categories.
            n.send(Update::Page { key: key_.into(), page: Ok(Page { title: "Loaded".into(), ..Page::default() }) });
            a.poll_inbox();
            assert_eq!(a.shown_page().map(|p| p.load.clone()), Some(Load::Ready));
            key(&mut a, KeyCode::Esc);
            assert!(a.shown_page().is_none());
            assert_eq!(selected(&a), row);
        }
    }

    #[test]
    fn a_failure_says_why_and_r_or_coming_back_asks_again() {
        let (mut a, n, browsed) = with_source();
        a.prepare();
        arrive(&mut a, &n, Err("offline".into()));
        assert_eq!(a.search.landing.state, LandingState::Failed("offline".into()));
        assert_eq!(rows(&a), ["[Browse]"]);
        key(&mut a, KeyCode::Esc);
        // `r` asks again (not repeat) while they failed.
        let repeat = a.repeat();
        ch(&mut a, 'r');
        assert_eq!(a.repeat(), repeat, "r was not repeat here");
        assert_eq!(browsed.borrow().len(), 2);
        assert_eq!(a.search.landing.state, LandingState::Loading);
        arrive(&mut a, &n, Err("Apple Music did not answer".into()));
        // Coming back to the view asks again too.
        ch(&mut a, '5');
        ch(&mut a, '4');
        assert_eq!(browsed.borrow().len(), 3);
        arrive(&mut a, &n, Ok(page()));
        assert_eq!(a.search.landing.state, LandingState::Ready);
        // Loaded: `r` is repeat again, and coming back asks nothing (until they are old).
        ch(&mut a, 'r');
        assert_ne!(a.repeat(), repeat);
        ch(&mut a, '5');
        ch(&mut a, '4');
        assert_eq!(browsed.borrow().len(), 3);
        // Old ones are asked for again when the view shows them, and stay on screen meanwhile.
        let Some(old) = Instant::now().checked_sub(PAGE_LIFE) else { return };
        a.search.landing.loaded_at = Some(old);
        ch(&mut a, '5');
        ch(&mut a, '4');
        assert_eq!(browsed.borrow().len(), 4);
        assert_eq!(rows(&a).len(), 6, "the old ones stay until the new ones come");
        arrive(&mut a, &n, Err("offline".into()));
        assert_eq!(a.search.landing.state, LandingState::Ready, "a failed refresh keeps them");
        assert_eq!(rows(&a).len(), 6);
    }

    #[test]
    fn without_a_browse_source_the_empty_box_has_no_categories() {
        let mut a = app(10);
        a.prepare();
        assert_eq!(a.search.landing.state, LandingState::Off);
        assert_eq!(a.search.row_count(), 0);
        key(&mut a, KeyCode::Esc);
        let repeat = a.repeat();
        ch(&mut a, 'r');
        assert_ne!(a.repeat(), repeat, "r is repeat");
    }
}

// ---- an artist's page: Play, Shuffle, Favourite ----

mod artist_page {
    use super::*;

    fn artist_page() -> Page {
        let s = |i: usize| Item::Song(Song { catalog_id: Some(format!("top{i}")), name: format!("Top {i}"), duration_ms: 1000, ..Song::default() });
        Page {
            title: "Made Up Band".into(),
            shelves: vec![
                Shelf { title: "Latest Release".into(), items: vec![Item::Album(Album { catalog_id: Some("al1".into()), ..Album::default() })] },
                Shelf { title: "Top Songs".into(), items: (0..5).map(s).collect() },
                Shelf { title: "Similar Artists".into(), items: vec![Item::Artist(Artist { catalog_id: Some("ar2".into()), ..Artist::default() })] },
            ],
            ..Page::default()
        }
    }

    fn opened() -> (TestApp, Notifier, Rc<RefCell<Vec<Request>>>, mpsc::Sender<Outcome>) {
        let mut a = app(10);
        let (n, inbox) = inbox();
        a.set_inbox(inbox);
        a.set_browse_source(|_| {});
        let asked: Rc<RefCell<Vec<Request>>> = Rc::default();
        let log = asked.clone();
        let (tx, rx) = mpsc::channel::<Outcome>();
        a.set_actions(move |r| log.borrow_mut().push(r), rx);
        key(&mut a, KeyCode::Esc);
        a.open_page_labelled("artist:ar1", "Made Up Band");
        (a, n, asked, tx)
    }

    #[test]
    fn p_plays_the_top_songs_in_order_and_s_shuffles_them() {
        let (mut a, n, _asked, _tx) = opened();
        sent(&mut a);
        ch(&mut a, 'P');
        assert!(a.queue().is_empty(), "nothing while the page loads");
        assert_eq!(a.status(), Some("The artist's page is still loading"));
        n.send(Update::Page { key: "artist:ar1".into(), page: Ok(artist_page()) });
        a.poll_inbox();
        assert!(a.list_open(), "the help bar offers P and S");
        ch(&mut a, 'P');
        assert_eq!(queue_ids(&a), ["top0", "top1", "top2", "top3", "top4"]);
        assert!(!a.queue().shuffle());
        assert_eq!(sent(&mut a)[0], play("top0"));
        let mut firsts = std::collections::HashSet::new();
        for _ in 0..16 {
            ch(&mut a, 'S');
            assert!(a.queue().shuffle());
            let mut q = queue_ids(&a);
            q.sort();
            assert_eq!(q, ["top0", "top1", "top2", "top3", "top4"], "the top songs, nothing else");
            firsts.insert(cur(&a));
        }
        assert!(firsts.len() > 1, "a random one starts: {firsts:?}");
        // A page with no top songs says so.
        let mut bare = artist_page();
        bare.shelves.remove(1);
        a.open_page_labelled("artist:ar3", "Bare");
        n.send(Update::Page { key: "artist:ar3".into(), page: Ok(bare) });
        a.poll_inbox();
        ch(&mut a, 'P');
        assert_eq!(a.status(), Some("Nothing here is available to play"));
    }

    #[test]
    fn f_favourites_the_artist_and_removes_them_once_they_are_one() {
        let (mut a, n, asked, tx) = opened();
        n.send(Update::Page { key: "artist:ar1".into(), page: Ok(artist_page()) });
        a.poll_inbox();
        ch(&mut a, 'F');
        let artist = Item::Artist(Artist { catalog_id: Some("ar1".into()), name: "Made Up Band".into(), ..Artist::default() });
        let reqs = std::mem::take(&mut *asked.borrow_mut());
        assert!(reqs.contains(&Request::Rate { item: artist.clone(), rating: Rating::Love }), "{reqs:?}");
        assert!(reqs.contains(&Request::Ratings { kind: crate::actions::Rated::Artist, ids: vec!["ar1".into()] }), "{reqs:?}");
        // The worker says it is a Favourite now: F removes it.
        tx.send(Outcome::Rated { key: "ar1".into(), rating: Rating::Love }).unwrap();
        n.send(Update::ActionDone { message: "Added \"Made Up Band\" to Favourites".into(), library_changed: false });
        a.poll_inbox();
        ch(&mut a, 'F');
        assert!(asked.borrow().contains(&Request::Rate { item: artist, rating: Rating::None }), "{:?}", asked.borrow());
        // Elsewhere F is nothing.
        let before = asked.borrow().len();
        key(&mut a, KeyCode::Esc);
        ch(&mut a, 'F');
        assert_eq!(asked.borrow().len(), before);
    }
}

// ---- albums in the search view ----

mod search_albums {
    use super::*;

    fn track(id: &str, name: &str, artist: &str, album: &str, n: u32) -> Song {
        Song {
            catalog_id: Some(id.into()),
            library_id: Some(format!("i.{id}")),
            name: name.into(),
            artist: artist.into(),
            album: album.into(),
            album_artist: Some(artist.into()),
            duration_ms: 200_000,
            track_number: Some(n),
            year: Some(1979),
            ..Song::default()
        }
    }

    /// Two Pink Floyd albums, a song on a compilation (its album artist is Various Artists) and a
    /// song elsewhere.
    fn library() -> Vec<Song> {
        let mut compilation = track("v1", "Wish You Were Here", "Pink Floyd", "Now Hear This", 1);
        compilation.album_artist = Some("Various Artists".into());
        vec![
            track("r1", "Speak to Me", "Pink Floyd", "The Dark Side of the Moon", 1),
            track("r2", "Breathe", "Pink Floyd", "The Dark Side of the Moon", 2),
            track("r3", "Time", "Pink Floyd", "The Dark Side of the Moon", 3),
            track("w1", "In the Flesh?", "Pink Floyd", "The Wall", 1),
            track("w2", "Another Brick in the Wall", "Pink Floyd", "The Wall", 2),
            track("m1", "Moonlight", "Someone", "Nights", 1),
            compilation,
        ]
    }

    fn hooked() -> (TestApp, Asked, Asked, Notifier) {
        let mut a = app_with(FakeCatalog::new(library()));
        let (searches, n) = hook(&mut a);
        let albums: Asked = Rc::default();
        let log = albums.clone();
        a.set_album_fetcher(move |id| log.borrow_mut().push(id));
        (a, searches, albums, n)
    }

    fn apple_song(i: usize) -> Song {
        Song { catalog_id: Some(format!("a{i}")), name: format!("Apple Song {i}"), artist: "Pink Floyd".into(), album: "Animals".into(), duration_ms: 180_000, ..Song::default() }
    }

    fn apple_album(id: &str, name: &str, artist: &str) -> Album {
        Album { catalog_id: Some(id.into()), name: name.into(), artist: artist.into(), year: Some(1977), track_count: Some(5), ..Album::default() }
    }

    /// Apple Music's albums for "pink": "THE WALL" is the library's "The Wall" (same name and
    /// artist, folded), the other two are not in the library.
    fn apple_albums() -> Vec<Album> {
        vec![apple_album("am1", "Animals", "Pink Floyd"), apple_album("am2", "THE WALL", "pink floyd"), apple_album("am3", "Meddle", "Pink Floyd")]
    }

    fn answer(a: &mut TestApp, n: &Notifier, query: &str, songs: Vec<Song>, albums: Vec<Album>) {
        deliver(a, n, query, Found { songs, albums, ..Found::default() });
    }

    fn album_tracks(a: &mut TestApp, n: &Notifier, album_id: &str, songs: Vec<Song>) {
        n.send(Update::CatalogAlbumTracks { album_id: album_id.into(), songs });
        a.poll_inbox();
    }

    fn names(albums: &[Album]) -> Vec<&str> {
        albums.iter().map(|al| al.name.as_str()).collect()
    }

    fn opened_ids(a: &TestApp) -> Vec<String> {
        a.search_album().map_or(Vec::new(), |al| al.open.songs.iter().map(|s| s.catalog_id.clone().unwrap_or_default()).collect())
    }

    /// The search list for "pink" once Apple Music answered (`hooked`, then `answer`).
    const PINK: [&str; 18] = [
        "song w2",
        "song r2",
        "song w1",
        "song r1",
        "song r3",
        "song v1",
        "[Albums]",
        "album The Wall",
        "album The Dark Side of the Moon",
        "[Artists]",
        "artist Pink Floyd",
        "[Apple Music]",
        "[Albums on Apple Music]",
        "album Animals",
        "album Meddle",
        "[Songs on Apple Music]",
        "song a0",
        "song a1",
    ];

    fn pink(a: &mut TestApp, n: &Notifier) {
        typed(a, "pink");
        // Its last song is among the library results already: not listed twice.
        answer(a, n, "pink", vec![apple_song(0), apple_song(1), track("w1", "In the Flesh?", "Pink Floyd", "The Wall", 1)], apple_albums());
        assert_eq!(rows(a), PINK);
    }

    #[test]
    fn library_and_apple_music_albums_get_sections_and_the_cursor_moves_through_them_all() {
        let (mut a, _searches, _albums, n) = hooked();
        typed(&mut a, "pink");
        // Library songs, the library albums (name matches above artist-only ones, then shorter
        // names: here both by artist), the library's artist, then Apple Music, waiting.
        assert_eq!(rows(&a), PINK[..12]);
        assert_eq!(names(a.search_album_results()), ["The Wall", "The Dark Side of the Moon"]);
        let wall = &a.search_album_results()[0];
        assert_eq!((wall.artist.as_str(), wall.year, wall.track_count), ("Pink Floyd", Some(1979), Some(2)));
        answer(&mut a, &n, "pink", vec![apple_song(0), apple_song(1), track("w1", "In the Flesh?", "Pink Floyd", "The Wall", 1)], apple_albums());
        assert_eq!(rows(&a), PINK);
        assert_eq!(names(a.catalog_albums()), ["Animals", "Meddle"], "THE WALL by pink floyd is the library's");
        assert_eq!((a.search.catalog.found(), a.search.catalog.albums_found()), (3, 3));
        assert_eq!(a.search.header_row(), Some(11));

        // One list: every header is stepped over, down and up.
        key(&mut a, KeyCode::Esc);
        for _ in 0..5 {
            ch(&mut a, 'j');
        }
        assert_eq!(selected(&a), "song v1");
        ch(&mut a, 'j');
        assert_eq!(selected(&a), "album The Wall", "over the Albums header");
        ch(&mut a, 'j');
        ch(&mut a, 'j');
        assert_eq!(selected(&a), "artist Pink Floyd", "over the Artists header");
        ch(&mut a, 'j');
        assert_eq!(selected(&a), "album Animals", "over the two Apple Music headers");
        ch(&mut a, 'j');
        ch(&mut a, 'j');
        assert_eq!(selected(&a), "song a0");
        ch(&mut a, 'G');
        assert_eq!(selected(&a), "song a1");
        ch(&mut a, 'k');
        ch(&mut a, 'k');
        assert_eq!(selected(&a), "album Meddle", "and back over it");
        ch(&mut a, 'k');
        ch(&mut a, 'k');
        assert_eq!(selected(&a), "artist Pink Floyd");
        ch(&mut a, 'k');
        assert_eq!(selected(&a), "album The Dark Side of the Moon");
        ch(&mut a, 'k');
        ch(&mut a, 'k');
        assert_eq!(selected(&a), "song v1");
        ch(&mut a, 'g');
        assert_eq!(a.search.cursor.selected, 0);
        key(&mut a, KeyCode::PageDown);
        assert_eq!(selected(&a), "artist Pink Floyd", "a page of 10 rows");
        key(&mut a, KeyCode::PageDown);
        assert_eq!(selected(&a), "song a1");

        // The same answer again (the worker's cache), or one for a query typed past, change
        // nothing.
        a.take_dirty();
        answer(&mut a, &n, "pink", vec![], vec![apple_album("am9", "Wish", "Pink Floyd")]);
        assert_eq!(names(a.catalog_albums()), ["Animals", "Meddle"]);
        assert!(!a.take_dirty());
        ch(&mut a, '/');
        typed(&mut a, " f");
        answer(&mut a, &n, "pink", vec![], apple_albums());
        assert!(a.catalog_albums().is_empty(), "\"pink\" is not the query any more");
        assert_eq!(a.catalog_state(), &CatalogState::Pending);
    }

    #[test]
    fn apple_music_albums_already_in_the_library_are_dropped_by_catalogue_id_or_name_and_artist() {
        let (mut a, _searches, _albums, n) = hooked();
        typed(&mut a, "pink");
        // A library album that knows its catalogue id (the real library does).
        a.search.albums[1].catalog_id = Some("am-dsotm".into());
        let mut remaster = apple_album("am-dsotm", "The Dark Side of the Moon (50th Anniversary)", "Pink Floyd");
        remaster.year = Some(2023);
        answer(&mut a, &n, "pink", vec![apple_song(0)], vec![remaster, apple_album("am2", "The  Wall!", "PINK FLOYD"), apple_album("am1", "Animals", "Pink Floyd")]);
        assert_eq!(names(a.catalog_albums()), ["Animals"]);
        // Every album Apple Music found is in the library: no albums header in its section.
        let (mut b, _searches, _albums, n) = hooked();
        typed(&mut b, "pink");
        answer(&mut b, &n, "pink", vec![apple_song(0)], vec![apple_album("am2", "The Wall", "Pink Floyd")]);
        assert_eq!(b.search.catalog.albums_found(), 1);
        assert_eq!(rows(&b)[11..], ["[Apple Music]", "[Songs on Apple Music]", "song a0"]);
    }

    #[test]
    fn the_cursor_starts_below_a_header_when_only_albums_and_artists_match() {
        // "various" is only the compilation's album artist: no song matches, one album and one
        // artist do.
        let mut a = app_with(FakeCatalog::new(library()));
        typed(&mut a, "various");
        assert!(a.search_results().is_empty());
        assert_eq!(rows(&a), ["[Albums]", "album Now Hear This", "[Artists]", "artist Various Artists"]);
        assert_eq!(selected(&a), "album Now Hear This");
        key(&mut a, KeyCode::Esc);
        ch(&mut a, 'k');
        ch(&mut a, 'g');
        assert_eq!(selected(&a), "album Now Hear This", "Up and Home stay below the header");

        // With Apple Music hooked up, its answer comes below; the cursor stays on the album.
        let (mut b, _searches, _albums, n) = hooked();
        typed(&mut b, "various");
        answer(&mut b, &n, "various", vec![], vec![apple_album("am5", "Various Hits", "Various Artists")]);
        assert_eq!(
            rows(&b),
            ["[Albums]", "album Now Hear This", "[Artists]", "artist Various Artists", "[Apple Music]", "[Albums on Apple Music]", "album Various Hits"]
        );
        assert_eq!(selected(&b), "album Now Hear This");
        key(&mut b, KeyCode::Esc);
        ch(&mut b, 'j');
        ch(&mut b, 'j');
        assert_eq!(selected(&b), "album Various Hits", "over two headers in a row");
        ch(&mut b, 'k');
        assert_eq!(selected(&b), "artist Various Artists");

        // Nothing in the library: the cursor waits on the Apple Music header until its albums
        // come, then moves onto the first.
        let (mut c, _searches, _albums, n) = hooked();
        typed(&mut c, "meddle");
        assert_eq!(rows(&c), ["[Apple Music]"]);
        answer(&mut c, &n, "meddle", vec![], vec![apple_album("am3", "Meddle", "Pink Floyd")]);
        assert_eq!(selected(&c), "album Meddle");
    }

    #[test]
    fn enter_on_a_library_album_opens_it_in_place_and_esc_goes_back_to_where_the_cursor_was() {
        let (mut a, _searches, asked, n) = hooked();
        pink(&mut a, &n);
        sent(&mut a);
        // From the search box: Down over five songs, over the header, then one more.
        for _ in 0..7 {
            key(&mut a, KeyCode::Down);
        }
        assert!(a.search_focused());
        assert_eq!(selected(&a), "album The Dark Side of the Moon");
        key(&mut a, KeyCode::Enter);
        let open = a.search_album().expect("opened");
        assert_eq!(open.open.item.name, "The Dark Side of the Moon");
        assert!(!open.from_catalog && open.loading.is_none());
        assert_eq!(opened_ids(&a), ["r1", "r2", "r3"], "in track order");
        assert!(!a.search_focused(), "the keys act on the album now");
        assert!(asked.borrow().is_empty(), "a library album needs no worker");
        assert!(sent(&mut a).is_empty(), "opening plays nothing");

        // Enter on a track: it plays and the rest of the album follows.
        ch(&mut a, 'j');
        key(&mut a, KeyCode::Enter);
        assert_eq!(cur(&a), "r2");
        assert_eq!(queue_ids(&a), ["r2", "r3"]);
        assert_eq!(sent(&mut a), vec![play("r2"), prefetch(&["r3"])]);
        assert!(a.search_album().is_some(), "still open, as on the Albums view");

        // Esc: the results again, the cursor where it was.
        key(&mut a, KeyCode::Esc);
        assert!(a.search_album().is_none());
        assert_eq!(selected(&a), "album The Dark Side of the Moon");
        assert_eq!(rows(&a), PINK);
        // `/` goes back to the query, closing an opened album on the way.
        key(&mut a, KeyCode::Enter);
        assert!(a.search_album().is_some());
        ch(&mut a, '/');
        assert!(a.search_focused() && a.search_album().is_none());
        assert_eq!(selected(&a), "album The Dark Side of the Moon");
    }

    #[test]
    fn enter_on_an_apple_music_album_shows_loading_until_its_tracks_come_and_stale_ones_are_ignored() {
        let (mut a, _searches, asked, n) = hooked();
        pink(&mut a, &n);
        to_row(&mut a, "album Animals");
        sent(&mut a);
        key(&mut a, KeyCode::Enter);
        assert_eq!(*asked.borrow(), ["am1"], "the worker is asked for its tracks");
        let open = a.search_album().expect("opened");
        assert!(open.from_catalog);
        assert_eq!(open.loading.as_deref(), Some("am1"));
        assert!(open.open.songs.is_empty());
        // Nothing to play yet.
        ch(&mut a, 'j');
        key(&mut a, KeyCode::Enter);
        assert!(sent(&mut a).is_empty());
        assert!(a.queue().is_empty());

        // An answer for another album changes nothing; this album's tracks come later.
        a.take_dirty();
        album_tracks(&mut a, &n, "am3", vec![apple_song(30)]);
        assert_eq!(a.search_album().unwrap().loading.as_deref(), Some("am1"));
        assert!(!a.take_dirty());
        album_tracks(&mut a, &n, "am1", (10..14).map(apple_song).collect());
        assert!(a.take_dirty());
        assert_eq!(a.search_album().unwrap().loading, None);
        assert_eq!(opened_ids(&a), ["a10", "a11", "a12", "a13"]);
        // The same answer again (the worker's memory) is no news.
        album_tracks(&mut a, &n, "am1", vec![apple_song(99)]);
        assert_eq!(opened_ids(&a), ["a10", "a11", "a12", "a13"]);
        assert!(!a.take_dirty());

        // Enter on a track plays it and queues the rest of the album.
        ch(&mut a, 'j');
        key(&mut a, KeyCode::Enter);
        assert_eq!(cur(&a), "a11");
        assert_eq!(queue_ids(&a), ["a11", "a12", "a13"]);
        assert_eq!(sent(&mut a), vec![play("a11"), prefetch(&["a12", "a13"])]);
        key(&mut a, KeyCode::Esc);
        assert_eq!(selected(&a), "album Animals");

        // Opened, left before its tracks came, another opened: the first answer is stale.
        ch(&mut a, 'j');
        key(&mut a, KeyCode::Enter);
        key(&mut a, KeyCode::Esc);
        ch(&mut a, 'k');
        key(&mut a, KeyCode::Enter);
        assert_eq!(*asked.borrow(), ["am1", "am3", "am1"]);
        album_tracks(&mut a, &n, "am3", vec![apple_song(30)]);
        assert!(a.search_album().unwrap().open.songs.is_empty(), "Meddle's tracks are not Animals'");
        album_tracks(&mut a, &n, "am1", vec![apple_song(10)]);
        assert_eq!(opened_ids(&a), ["a10"]);

        // Tracks that could not be loaded: nothing to play, and Esc still goes back.
        key(&mut a, KeyCode::Esc);
        ch(&mut a, 'j');
        key(&mut a, KeyCode::Enter);
        album_tracks(&mut a, &n, "am3", vec![]);
        let open = a.search_album().unwrap();
        assert!(open.loading.is_none() && open.open.songs.is_empty());
        sent(&mut a);
        key(&mut a, KeyCode::Enter);
        assert!(sent(&mut a).is_empty());
        key(&mut a, KeyCode::Esc);
        assert_eq!(selected(&a), "album Meddle");
    }

    #[test]
    fn p_and_s_play_an_album_opened_from_search_once_it_has_tracks() {
        let (mut a, _searches, _asked, n) = hooked();
        pink(&mut a, &n);
        key(&mut a, KeyCode::Esc);
        let offered = |a: &TestApp| crate::ui::hint_line(a.list_open(), 500).contains("P play all  S shuffle all");
        assert!(!a.list_open() && !offered(&a), "not on the results");

        // A library album: P plays it all in order from its first track, shuffle off.
        to_row(&mut a, "album The Dark Side of the Moon");
        key(&mut a, KeyCode::Enter);
        assert!(a.list_open() && offered(&a));
        ch(&mut a, 's');
        assert!(a.queue().shuffle());
        ch(&mut a, 'j');
        ch(&mut a, 'j');
        sent(&mut a);
        ch(&mut a, 'P');
        assert!(!a.queue().shuffle(), "P turns shuffle off");
        assert_eq!(sent(&mut a), vec![play("r1"), prefetch(&["r2", "r3"])], "from the first track, wherever the cursor is");
        assert_eq!(queue_ids(&a), ["r1", "r2", "r3"]);
        // S: shuffle on, the whole album from a random track.
        let mut firsts = std::collections::HashSet::new();
        for _ in 0..16 {
            ch(&mut a, 'S');
            assert!(a.queue().shuffle());
            let mut q = queue_ids(&a);
            q.sort();
            assert_eq!(q, ["r1", "r2", "r3"], "the whole album, nothing else");
            assert_eq!(sent(&mut a)[0], play(&cur(&a)));
            firsts.insert(cur(&a));
        }
        assert!(firsts.len() > 1, "a random track starts: {firsts:?}");

        // An Apple Music album: nothing to play while its tracks load.
        key(&mut a, KeyCode::Esc);
        to_row(&mut a, "album Animals");
        key(&mut a, KeyCode::Enter);
        assert!(a.search_album().is_some_and(|al| al.loading.is_some()));
        assert!(!a.list_open() && !offered(&a));
        let before = queue_ids(&a);
        sent(&mut a);
        ch(&mut a, 'P');
        ch(&mut a, 'S');
        assert!(sent(&mut a).is_empty());
        assert_eq!(queue_ids(&a), before);
        // Its tracks came: P and S play them.
        album_tracks(&mut a, &n, "am1", (10..14).map(apple_song).collect());
        assert!(a.list_open() && offered(&a));
        sent(&mut a);
        ch(&mut a, 'P');
        assert_eq!(sent(&mut a), vec![play("a10"), prefetch(&["a11", "a12"])]);
        assert_eq!(queue_ids(&a), ["a10", "a11", "a12", "a13"]);
    }

    #[test]
    fn apple_music_albums_the_library_holds_are_dropped_even_when_the_search_does_not_show_them() {
        // Thirty Pink Floyd albums: the Albums section shows 25 of them.
        let songs: Vec<Song> = (0..30).map(|i| track(&format!("p{i}"), &format!("Track {i}"), "Pink Floyd", &format!("Record {i:02}"), 1)).collect();
        let mut a = app_with(FakeCatalog::new(songs));
        let (_asked, n) = hook(&mut a);
        typed(&mut a, "pink");
        assert_eq!(a.search_album_results().len(), ALBUM_RESULTS);
        assert!(!names(a.search_album_results()).contains(&"Record 29"));
        answer(&mut a, &n, "pink", vec![], vec![apple_album("am29", "Record 29", "Pink Floyd"), apple_album("am1", "Animals", "Pink Floyd")]);
        assert_eq!(names(a.catalog_albums()), ["Animals"], "Record 29 is in the library, shown or not");
        assert_eq!(a.search.catalog.albums_found(), 2);

        // A misspelt query: the library finds nothing, Apple Music's fuzzy search still finds the
        // user's own album.
        typed(&mut a, " flyod");
        assert!(a.search_album_results().is_empty() && a.search_results().is_empty());
        answer(&mut a, &n, "pink flyod", vec![], vec![apple_album("am3", "RECORD 03", "pink floyd"), apple_album("am1", "Animals", "Pink Floyd")]);
        assert_eq!(names(a.catalog_albums()), ["Animals"]);
        assert_eq!(rows(&a), ["[Apple Music]", "[Albums on Apple Music]", "album Animals"]);
    }

    #[test]
    fn the_song_under_the_cursor_is_prefetched_in_an_opened_album_and_an_album_row_prefetches_nothing() {
        let (mut a, _searches, _asked, n) = hooked();
        a.on_engine_event(Event::Ready { startup_ms: 1 });
        a.enable_highlight_prefetch();
        pink(&mut a, &n);
        key(&mut a, KeyCode::Esc);
        for _ in 0..5 {
            ch(&mut a, 'j');
        }
        sent(&mut a);
        ch(&mut a, 'j');
        assert_eq!(selected(&a), "album The Wall");
        assert_eq!(sent(&mut a), vec![prefetch(&[])], "no song under the cursor");
        key(&mut a, KeyCode::Enter);
        assert_eq!(opened_ids(&a), ["w1", "w2"]);
        assert_eq!(sent(&mut a), vec![prefetch(&["w1"])], "the album's first track");
        ch(&mut a, 'j');
        assert_eq!(sent(&mut a), vec![prefetch(&["w2"])]);
        key(&mut a, KeyCode::Esc);
        assert_eq!(sent(&mut a), vec![prefetch(&[])]);

        // An Apple Music album: nothing while it loads, its first track once it came.
        to_row(&mut a, "album Meddle");
        sent(&mut a);
        key(&mut a, KeyCode::Enter);
        assert!(sent(&mut a).is_empty());
        album_tracks(&mut a, &n, "am3", vec![apple_song(30), apple_song(31)]);
        assert_eq!(sent(&mut a), vec![prefetch(&["a30"])]);
    }

    #[test]
    fn a_and_shift_a_on_albums_in_search_queue_what_they_can() {
        let (mut a, _searches, _asked, n) = hooked();
        pink(&mut a, &n);
        to_row(&mut a, "album The Wall");
        ch(&mut a, 'a');
        assert_eq!(queue_ids(&a), ["w1", "w2"], "a on a library album queues all of it");
        assert_eq!(a.status(), Some("Added to the queue: 2 songs"));
        // An Apple Music album's tracks are known once it is open.
        to_row(&mut a, "album Meddle");
        ch(&mut a, 'A');
        assert_eq!(queue_ids(&a), ["w1", "w2"]);
        assert_eq!(a.status(), Some("Open the album (Enter) to add its songs"));
        key(&mut a, KeyCode::Enter);
        album_tracks(&mut a, &n, "am3", vec![apple_song(30), apple_song(31)]);
        ch(&mut a, 'j');
        ch(&mut a, 'a');
        assert_eq!(queue_ids(&a), ["w1", "w2", "a31"], "a in an opened album adds the track");
    }

    #[test]
    fn a_library_reload_keeps_an_opened_album_and_a_new_query_closes_it() {
        let (mut a, searches, _asked, n) = hooked();
        pink(&mut a, &n);
        to_row(&mut a, "album The Dark Side of the Moon");
        key(&mut a, KeyCode::Enter);
        let asked_before = searches.borrow().len();
        // A sync finished: the same query is searched again, the album stays open over it.
        n.send(Update::LibraryChanged("Library up to date".into()));
        a.poll_inbox();
        a.prepare();
        assert_eq!(a.search_album().map(|al| al.open.item.name.as_str()), Some("The Dark Side of the Moon"));
        assert_eq!(searches.borrow().len(), asked_before, "the same query: Apple Music is not asked again");
        key(&mut a, KeyCode::Esc);
        assert_eq!(selected(&a), "album The Dark Side of the Moon", "the results' cursor stayed put");
        // A new query (typed after `/`, which closes it anyway) never shows an old album.
        key(&mut a, KeyCode::Enter);
        ch(&mut a, '/');
        typed(&mut a, " dark");
        assert!(a.search_album().is_none());
        assert_eq!(names(a.search_album_results()), ["The Dark Side of the Moon"]);
    }

    #[test]
    fn the_largest_search_list_moves_and_opens_albums_within_a_loose_limit() {
        // Largest plausible search view: a full page of library songs (SEARCH_LIMIT), a full
        // Albums section, and 25 Apple Music albums and 25 Apple Music songs below them.
        let mut a = app_with(FakeCatalog::new((0..2_000).map(|i| song(i, true)).collect()));
        let asked: Asked = Rc::default();
        let log = asked.clone();
        a.set_catalog_search(|_| {});
        a.set_album_fetcher(move |id| log.borrow_mut().push(id));
        let (n, inbox) = inbox();
        a.set_inbox(inbox);
        typed(&mut a, "album 1");
        assert_eq!(a.search_results().len(), SEARCH_LIMIT);
        assert_eq!(a.search_album_results().len(), ALBUM_RESULTS);
        let albums: Vec<Album> = (0..25).map(|i| apple_album(&format!("am{i}"), &format!("Apple Album {i}"), "Someone Else")).collect();
        answer(&mut a, &n, "album 1", (0..25).map(apple_song).collect(), albums);
        let len = SEARCH_LIMIT + 1 + ALBUM_RESULTS + 1 + 1 + 25 + 1 + 25;
        assert_eq!(a.search.row_count(), len);
        key(&mut a, KeyCode::Esc);

        let t = Instant::now();
        // Every row, one step at a time, down and back up.
        for _ in 0..len {
            ch(&mut a, 'j');
        }
        assert_eq!(selected(&a), "song a24");
        for _ in 0..len {
            ch(&mut a, 'k');
        }
        assert_eq!(a.search.cursor.selected, 0);
        // The far ends, a thousand times; then open and leave the last album 200 times.
        for _ in 0..1000 {
            ch(&mut a, 'G');
            ch(&mut a, 'g');
        }
        a.search.cursor.selected = a.search.section_row(Section::CatalogSongs).unwrap() - 1;
        assert_eq!(selected(&a), "album Apple Album 24");
        for _ in 0..200 {
            key(&mut a, KeyCode::Enter);
            key(&mut a, KeyCode::Esc);
        }
        let took = t.elapsed();
        assert_eq!(asked.borrow().len(), 200);
        assert_eq!(selected(&a), "album Apple Album 24");
        eprintln!("{len} search rows: 2 x {len} steps, 2,000 jumps, 200 opens: {took:?}");
        assert!(took < Duration::from_millis(1500), "took {took:?}");
    }
}

// ---- the largest plausible library ----

#[test]
fn the_largest_plausible_library_searches_every_section_without_errors() {
    // 50,000 songs (the demo library: songs, albums, artists, two dozen playlists) with
    // Apple Music hooked up: each query searches every library section and gets a full answer of
    // every kind; the list is walked to its end. A loose time, not a speed budget.
    let mut a = app_with(FakeCatalog::demo(50_000));
    let (asked, n) = hook(&mut a);
    let t = Instant::now();
    let full = |q: &str| Found {
        top: (0..TOP).map(|i| Item::Song(apple(i))).collect(),
        songs: apples(25),
        albums: (0..25).map(|i| Album { catalog_id: Some(format!("am{i}")), name: format!("{q} {i}"), ..Album::default() }).collect(),
        artists: (0..25).map(|i| Artist { catalog_id: Some(format!("ar{i}")), name: format!("{q} {i}"), ..Artist::default() }).collect(),
        playlists: (0..25).map(|i| Playlist { catalog_id: Some(format!("pl.{i}")), name: format!("{q} {i}"), ..Playlist::default() }).collect(),
        stations: (0..25).map(|i| prestissimo_apple::browse::Station { id: format!("ra.{i}"), ..Default::default() }).collect(),
        shows: (0..25).map(|i| prestissimo_apple::browse::Show { id: format!("sh{i}"), ..Default::default() }).collect(),
    };
    const TOP: usize = prestissimo_apple::search::TOP_RESULTS;
    let mut most = 0;
    for q in ["e", "vol", "the", "electric blue", "ava hart", "focus", "summer 2025", "zzzz qqq", "midnight river vol"] {
        a.handle_key(ctrl('u'));
        typed(&mut a, q);
        if crate::online::searchable(q) {
            deliver(&mut a, &n, q, full(q));
            assert_eq!(a.catalog_state(), &CatalogState::Ready, "{q}");
        }
        let rows = a.search.row_count();
        most = most.max(rows);
        key(&mut a, KeyCode::Esc);
        ch(&mut a, 'G');
        ch(&mut a, 'g');
        ch(&mut a, '/');
    }
    assert!(!a.search_artist_results().is_empty() || !a.search_results().is_empty());
    assert!(most > SEARCH_LIMIT, "a full list: {most} rows");
    assert_eq!(a.search_playlist_results().len(), 0, "\"midnight river vol\" names no playlist");
    a.handle_key(ctrl('u'));
    typed(&mut a, "focus");
    assert_eq!(a.search_playlist_results().iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Focus"]);
    typed(&mut a, " ");
    a.handle_key(ctrl('u'));
    typed(&mut a, "ava");
    assert!(a.search_artist_results().iter().all(|ar| prestissimo_library::fold(&ar.name).split(' ').any(|w| w.starts_with("ava"))));
    let took = t.elapsed();
    eprintln!("every section over 50,000 songs, {} queries: {took:?}", asked.borrow().len());
    assert!(took < Duration::from_secs(20), "took {took:?}");
}
