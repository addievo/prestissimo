//! Whole-screen tests on ratatui's TestBackend with a 50,000-song library: the wall-clock budgets
//! the player has to meet, and what the screen shows.

use prestissimo_apple::LyricLine;
use prestissimo_protocol::{Command, Event};
use prestissimo_tui::app::{PlayState, View};
use prestissimo_tui::{ui, App, FakeCatalog, RecordingEngine, Saved};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use ratatui::Terminal;
use std::time::{Duration, Instant};

const SONGS: usize = 50_000;
const W: u16 = 200;
const H: u16 = 60;

type TestApp = App<FakeCatalog, RecordingEngine>;

fn p95(mut xs: Vec<Duration>) -> Duration {
    xs.sort_unstable();
    xs[(xs.len() * 95).div_ceil(100) - 1]
}

fn new_app(catalog: FakeCatalog, view: View) -> TestApp {
    // No sidebar: these screens are about the lists, at fixed columns (the sidebar has its own
    // test below).
    let mut app = App::new(catalog, RecordingEngine::default(), Saved { volume: 0.5, view, sidebar: false, ..Saved::default() }).with_seed(5);
    app.resize(W, H);
    app
}

fn terminal() -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(W, H)).unwrap()
}

fn draw(term: &mut Terminal<TestBackend>, app: &TestApp) {
    term.draw(|f| ui::render(f, app)).unwrap();
}

fn press(app: &mut TestApp, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    app.prepare();
}

fn line(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
}

fn screen(term: &Terminal<TestBackend>) -> Vec<String> {
    let buf = term.backend().buffer();
    (0..buf.area.height).map(|y| line(buf, y)).collect()
}

/// Row and cell column of the first occurrence (every cell here holds a one-char symbol).
fn find(term: &Terminal<TestBackend>, needle: &str) -> Option<(u16, usize)> {
    screen(term).iter().enumerate().find_map(|(y, l)| l.find(needle).map(|b| (y as u16, l[..b].chars().count())))
}

// ---- budgets ----

#[test]
fn first_full_frame_is_under_50ms_from_app_construction() {
    for view in [View::Search, View::Songs, View::Albums, View::Playlists, View::Queue] {
        let catalog = FakeCatalog::demo(SONGS);
        let t = Instant::now();
        let mut app = App::new(catalog, RecordingEngine::default(), Saved { volume: 0.5, view, ..Saved::default() });
        app.resize(W, H);
        let mut term = terminal();
        draw(&mut term, &app);
        let took = t.elapsed();
        eprintln!("first frame ({view:?}, {SONGS} songs, {W}x{H}): {took:?}");
        assert!(took < Duration::from_millis(50), "first frame of {view:?} took {took:?}");
        assert!(find(&term, "prestissimo").is_some());
    }
    // And the songs view really shows the top of the library.
    let catalog = FakeCatalog::demo(SONGS);
    let first = catalog.all_songs()[0].name.clone();
    let app = new_app(catalog, View::Songs);
    let mut term = terminal();
    draw(&mut term, &app);
    assert_eq!(find(&term, "50,000 songs").map(|p| p.0), Some(1));
    assert_eq!(find(&term, &first).map(|p| p.0), Some(3), "the first song is on the first list row");
}

#[test]
fn search_keystroke_update_plus_render_p95_under_16ms() {
    let mut app = new_app(FakeCatalog::demo(SONGS), View::Search);
    let mut term = terminal();
    draw(&mut term, &app);
    assert!(app.search_focused());

    let mut keys: Vec<KeyCode> = Vec::new();
    // Broad single letters (hundreds of matches), a narrowing phrase, a miss, and deleting it all;
    // then the slowest searches: a common longest word with a rare filter word, so every hit of
    // the common word is checked and the result cap is never reached ("vol" is in every album).
    for text in ["e", "midnight river", "the golden heart", "zzzz qqq", "the zz", "heart qqq", "vol zz"] {
        keys.extend(text.chars().map(KeyCode::Char));
        keys.extend(std::iter::repeat_n(KeyCode::Backspace, text.chars().count()));
    }
    keys.extend("electric blue".chars().map(KeyCode::Char));

    let mut times = Vec::with_capacity(keys.len());
    let mut most_results = 0;
    for code in keys {
        let t = Instant::now();
        press(&mut app, code);
        draw(&mut term, &app);
        times.push(t.elapsed());
        most_results = most_results.max(app.search_results().len());
    }
    let (n, p, worst) = (times.len(), p95(times.clone()), *times.iter().max().unwrap());
    eprintln!("search keystrokes: {n}, p95 {p:?}, worst {worst:?}");
    assert!(p < Duration::from_millis(16), "per-keystroke p95 {p:?}");
    assert_eq!(most_results, prestissimo_tui::app::SEARCH_LIMIT, "a one-letter query fills the result list");
    assert_eq!(app.search_query(), "electric blue");
    assert!(!app.search_results().is_empty());
    let (y, _) = find(&term, "Electric Blue").expect("results on screen");
    assert!(y >= 3);
}

#[test]
fn paging_down_50k_songs_with_a_render_each_step_p95_under_8ms() {
    let mut app = new_app(FakeCatalog::demo(SONGS), View::Songs);
    let mut term = terminal();
    draw(&mut term, &app);
    let mut times = Vec::with_capacity(100);
    for _ in 0..100 {
        let t = Instant::now();
        press(&mut app, KeyCode::PageDown);
        draw(&mut term, &app);
        times.push(t.elapsed());
    }
    let (p, worst) = (p95(times.clone()), *times.iter().max().unwrap());
    eprintln!("PgDn x100 over {SONGS} songs: p95 {p:?}, worst {worst:?}");
    assert!(p < Duration::from_millis(8), "PgDn p95 {p:?}");
    let rows = prestissimo_tui::ui::list_rows(H);
    let expected = app.catalog().all_songs()[100 * rows].name.clone();
    assert!(screen(&term).iter().any(|l| l.contains(&expected)), "row {} is on screen", 100 * rows);

    // The far end of the list, too.
    let t = Instant::now();
    press(&mut app, KeyCode::Char('G'));
    draw(&mut term, &app);
    let took = t.elapsed();
    assert!(took < Duration::from_millis(8), "G took {took:?}");
    let last = app.catalog().all_songs().last().unwrap().name.clone();
    assert!(screen(&term).iter().any(|l| l.contains(&last)));
}

#[test]
fn playing_the_whole_50k_library_and_shuffling_it_stays_fast() {
    let mut app = new_app(FakeCatalog::demo(SONGS), View::Songs);
    let mut term = terminal();
    let first_playable = app.catalog().all_songs().iter().position(|s| s.catalog_id.is_some()).unwrap();
    for _ in 0..first_playable {
        press(&mut app, KeyCode::Char('j'));
    }
    draw(&mut term, &app);
    app.engine_mut().take_sent();

    // Enter answers like any keystroke: Play goes out and the frame is drawn from the rows in
    // memory; the rest of the library joins the queue right after the frame (the run loop calls
    // run_deferred before it waits for the next event).
    let t = Instant::now();
    press(&mut app, KeyCode::Enter);
    draw(&mut term, &app);
    let enter = t.elapsed();
    let sent = app.engine_mut().take_sent();
    assert!(matches!(sent[0], Command::Play { .. }), "Play goes out first: {sent:?}");
    assert!(matches!(&sent[1], Command::Prefetch { catalog_ids } if catalog_ids.len() == 2));
    assert!(app.has_deferred());
    let t = Instant::now();
    app.run_deferred();
    draw(&mut term, &app);
    let fill = t.elapsed();
    let playable = app.catalog().all_songs().iter().filter(|s| s.catalog_id.is_some()).count();
    assert_eq!(app.queue().len(), playable, "the queue is every playable song from the first on");
    assert!(app.engine_mut().take_sent().is_empty(), "the next two songs did not change");

    let t = Instant::now();
    press(&mut app, KeyCode::Char('s'));
    draw(&mut term, &app);
    let shuffle = t.elapsed();
    let t = Instant::now();
    press(&mut app, KeyCode::Char('s'));
    press(&mut app, KeyCode::Char('9'));
    draw(&mut term, &app);
    let unshuffle = t.elapsed();
    eprintln!(
        "Enter on {SONGS}: frame {enter:?}, queue fill after the frame {fill:?}, shuffle {shuffle:?}, unshuffle + queue view {unshuffle:?}"
    );
    assert!(enter < Duration::from_millis(16), "Enter took {enter:?}");
    assert!(fill < Duration::from_millis(100), "filling the queue took {fill:?}");
    assert!(shuffle < Duration::from_millis(50), "shuffle took {shuffle:?}");
    assert!(unshuffle < Duration::from_millis(50), "unshuffle took {unshuffle:?}");
}

#[test]
fn a_50k_playlist_opens_plays_and_queues_within_budget() {
    use prestissimo_tui::Catalog;
    let mut app = new_app(FakeCatalog::demo(SONGS), View::Playlists);
    let mut term = terminal();
    draw(&mut term, &app);
    let everything = app.catalog().playlists().unwrap().iter().position(|p| p.name == "Everything").unwrap();
    for _ in 0..everything {
        press(&mut app, KeyCode::Char('j'));
    }
    let playable = app.catalog().all_songs().iter().filter(|s| s.catalog_id.is_some()).count();
    let first_playable = app.catalog().all_songs().iter().position(|s| s.catalog_id.is_some()).unwrap();

    // Opening it: the catalogue hands over all 50,000 songs (its own cost, outside the TUI).
    let t = Instant::now();
    press(&mut app, KeyCode::Enter);
    draw(&mut term, &app);
    let open = t.elapsed();
    assert!(find(&term, "Everything").is_some() && find(&term, "50,000 songs").is_some());

    // Enter on its first playable song: the queue becomes the rest of the playlist at once,
    // sharing the opened songs (no copies, nothing deferred).
    for _ in 0..first_playable {
        press(&mut app, KeyCode::Char('j'));
    }
    app.engine_mut().take_sent();
    let t = Instant::now();
    press(&mut app, KeyCode::Enter);
    draw(&mut term, &app);
    let enter = t.elapsed();
    assert_eq!(app.queue().len(), playable);
    assert!(!app.has_deferred());
    assert!(matches!(app.engine_mut().take_sent()[0], Command::Play { .. }));

    // Back to the playlists, and `a` on the whole of it: one fetch from the catalogue.
    press(&mut app, KeyCode::Esc);
    let t = Instant::now();
    press(&mut app, KeyCode::Char('a'));
    draw(&mut term, &app);
    let add = t.elapsed();
    assert_eq!(app.queue().len(), 2 * playable);
    eprintln!("50,000-song playlist: open + frame {open:?}, Enter + frame {enter:?}, add all + frame {add:?}");
    assert!(enter < Duration::from_millis(16), "Enter took {enter:?}");
    assert!(open < Duration::from_millis(100), "opening took {open:?}");
    assert!(add < Duration::from_millis(100), "adding took {add:?}");
}

#[test]
fn an_idle_app_never_asks_for_a_redraw_or_a_tick() {
    let mut app = new_app(FakeCatalog::demo(1000), View::Search);
    let mut term = terminal();
    app.prepare();
    draw(&mut term, &app);
    assert!(app.take_dirty());
    assert!(!app.take_dirty(), "nothing changed, nothing to draw");
    assert!(!app.wants_tick(), "no timer while nothing plays");
    // Even a long run of polls with no events stays clean (and quick).
    let t = Instant::now();
    for _ in 0..100_000 {
        app.poll_engine();
        app.prepare();
    }
    assert!(!app.take_dirty());
    assert!(t.elapsed() < Duration::from_millis(50));
}

// ---- what the screen shows ----

fn play_first_playable(app: &mut TestApp) -> prestissimo_apple::Song {
    press(app, KeyCode::Esc);
    press(app, KeyCode::Char('5'));
    let i = app.catalog().all_songs().iter().position(|s| s.catalog_id.is_some()).unwrap();
    for _ in 0..i {
        press(app, KeyCode::Char('j'));
    }
    press(app, KeyCode::Enter);
    app.queue().current().unwrap().clone()
}

#[test]
fn now_playing_bar_shows_song_time_progress_and_volume() {
    let mut app = new_app(FakeCatalog::demo(2000), View::Search);
    let mut term = terminal();
    let song = play_first_playable(&mut app);
    let id = song.catalog_id.clone().unwrap();
    app.on_engine_event(Event::Playing { catalog_id: id.clone(), position: 65.0, duration: 200.0, first_audio_ms: Some(90) });
    draw(&mut term, &app);
    let s = screen(&term);
    let now = &s[(H - 3) as usize];
    assert!(now.contains(&song.name) && now.contains(&song.artist) && now.contains(&song.album), "{now}");
    assert!(now.contains('▶'));
    assert!(now.contains("vol 50%"));
    let progress = &s[(H - 2) as usize];
    assert!(progress.trim_start().starts_with("1:05") && progress.trim_end().ends_with("3:20"), "{progress}");
    let filled = progress.matches('━').count();
    let empty = progress.matches('─').count();
    let ratio = filled as f64 / (filled + empty) as f64;
    assert!((ratio - 0.325).abs() < 0.02, "progress {ratio}");
    // The playing row in the list is marked too.
    assert!(s.iter().skip(3).take(prestissimo_tui::ui::list_rows(H)).any(|l| l.contains('▶') && l.contains(&song.name)));

    press(&mut app, KeyCode::Char(' '));
    assert_eq!(app.player().state, PlayState::Paused);
    press(&mut app, KeyCode::Char('s'));
    press(&mut app, KeyCode::Char('r'));
    press(&mut app, KeyCode::Char('+'));
    draw(&mut term, &app);
    let now = &screen(&term)[(H - 3) as usize];
    assert!(now.contains('‖') && now.contains("shuffle") && now.contains("repeat all") && now.contains("vol 55%"), "{now}");

    app.on_engine_event(Event::NoOutputDevice);
    draw(&mut term, &app);
    assert!(screen(&term)[(H - 1) as usize].contains("No audio output"));
}

#[test]
fn unplayable_songs_are_dimmed() {
    let songs = (0..10)
        .map(|i| prestissimo_apple::Song {
            catalog_id: (i != 3 && i != 7).then(|| format!("{i}")),
            name: format!("Track {i:02}"),
            artist: "Someone".into(),
            album: "Something".into(),
            duration_ms: 180_000,
            ..Default::default()
        })
        .collect();
    let app = new_app(FakeCatalog::new(songs), View::Songs);
    let mut term = terminal();
    draw(&mut term, &app);
    let (i, j) = (3usize, 4usize);
    let buf = term.backend().buffer();
    let fg = |row: usize| {
        let y = 3 + row as u16;
        let x = line(buf, y).find(|c: char| c.is_alphanumeric()).unwrap() as u16;
        buf[(x, y)].fg
    };
    assert_eq!(fg(i), Color::DarkGray);
    assert_ne!(fg(j), Color::DarkGray);
    // And Enter on it does nothing.
    let mut app = app;
    for _ in 0..i {
        press(&mut app, KeyCode::Char('j'));
    }
    app.engine_mut().take_sent();
    press(&mut app, KeyCode::Enter);
    assert!(app.engine_mut().take_sent().is_empty());
    assert!(app.queue().is_empty());
}

#[test]
fn search_box_shows_the_caret_and_counts() {
    let mut app = new_app(FakeCatalog::demo(5000), View::Search);
    let mut term = terminal();
    press(&mut app, KeyCode::Char('/')); // into the search box (the app starts on the lists)
    for c in "neon".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    term.draw(|f| ui::render(f, &app)).unwrap();
    let title = &screen(&term)[1];
    assert!(title.starts_with(" / neon"), "{title}");
    assert!(title.contains(" songs"), "{title}");
    term.backend_mut().assert_cursor_position((7, 1));
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('6'));
    draw(&mut term, &app);
    assert!(screen(&term)[0].contains("6 Albums"));
    assert!(screen(&term)[1].contains("Albums"));
}

#[test]
fn lyrics_pane_has_a_placeholder_and_highlights_the_current_line() {
    let mut app = new_app(FakeCatalog::demo(500), View::Search);
    let mut term = terminal();
    let song = play_first_playable(&mut app);
    press(&mut app, KeyCode::Char('l'));
    draw(&mut term, &app);
    assert!(find(&term, "Lyrics will appear here").is_some());
    let id = song.catalog_id.unwrap();
    assert_eq!(app.lyrics_wanted(), Some(id.as_str()));
    let lines = (0..40)
        .map(|i| LyricLine { start_ms: Some(i * 5000), end_ms: Some(i * 5000 + 4900), text: format!("line number {i}") })
        .collect();
    app.set_lyrics(id.clone(), lines);
    app.on_engine_event(Event::Playing { catalog_id: id, position: 51.0, duration: 200.0, first_audio_ms: None });
    draw(&mut term, &app);
    let (y, x) = find(&term, "line number 10").expect("the current line is on screen");
    let cell = &term.backend().buffer()[(x as u16, y)];
    assert_eq!(cell.fg, Color::Rgb(250, 45, 85), "the current line is highlighted");
    press(&mut app, KeyCode::Char('l'));
    draw(&mut term, &app);
    assert!(find(&term, "line number").is_none());
}

#[test]
fn a_tiny_terminal_does_not_panic() {
    let mut app = new_app(FakeCatalog::demo(100), View::Songs);
    for (w, h) in [(1, 1), (10, 0), (0, 10), (0, 0), (10, 3), (24, 8), (30, 9), (50, 12)] {
        app.resize(w, h);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        draw(&mut term, &app);
        press(&mut app, KeyCode::Char('l'));
        draw(&mut term, &app);
    }
}

// ---- Apple Music catalogue search in the search view ----

type Asked = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

/// Hooks up a catalogue search that only records the queries, and a real inbox; answers are sent
/// through the returned notifier, as the search worker sends them.
fn hook_catalog(app: &mut TestApp) -> (prestissimo_tui::Notifier, Asked) {
    let asked: Asked = Default::default();
    let log = asked.clone();
    app.set_catalog_search(move |q| log.borrow_mut().push(q));
    let (notifier, inbox) = prestissimo_tui::inbox();
    app.set_inbox(inbox);
    (notifier, asked)
}

fn catalog_song(i: usize) -> prestissimo_apple::Song {
    prestissimo_apple::Song {
        catalog_id: Some(format!("apple-{i}")),
        name: format!("Catalogue Find {i:02}"),
        artist: "Somebody Elsewhere".into(),
        album: "Not In Your Library".into(),
        duration_ms: 201_000,
        ..Default::default()
    }
}

fn answer(app: &mut TestApp, n: &prestissimo_tui::Notifier, query: &str, songs: Vec<prestissimo_apple::Song>) {
    answer_found(app, n, query, prestissimo_tui::online::Found { songs, ..Default::default() });
}

fn answer_found(app: &mut TestApp, n: &prestissimo_tui::Notifier, query: &str, found: prestissimo_tui::online::Found) {
    n.send(prestissimo_tui::Update::CatalogResults { query: query.into(), found });
    app.poll_inbox();
}

/// The first list row (below the tabs, the box and the headings) containing `needle`.
fn list_row(term: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
    screen(term).iter().enumerate().skip(3).take(prestissimo_tui::ui::list_rows(H)).find(|(_, l)| l.contains(needle)).map(|(y, _)| y as u16)
}

#[test]
fn the_search_view_lists_apple_music_songs_in_a_section_below_the_library() {
    let library = ["Neon Rain", "Neon Lights", "Quiet Hours", "Paper Moon"]
        .iter()
        .enumerate()
        .map(|(i, name)| prestissimo_apple::Song {
            catalog_id: Some(format!("lib-{i}")),
            name: name.to_string(),
            artist: "Local Artist".into(),
            album: "Local Album".into(),
            duration_ms: 180_000,
            ..Default::default()
        })
        .collect();
    let mut app = new_app(FakeCatalog::new(library), View::Search);
    let (n, asked) = hook_catalog(&mut app);
    let mut term = terminal();
    draw(&mut term, &app);
    assert!(screen(&term)[1].contains("search your library and Apple Music"), "{}", screen(&term)[1]);
    press(&mut app, KeyCode::Char('/'));
    for c in "neon".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    assert_eq!(asked.borrow().last().map(String::as_str), Some("neon"));
    draw(&mut term, &app);
    // Two library rows (3 and 4), then the section header, waiting.
    let header = list_row(&term, "Apple Music").expect("the section header");
    assert_eq!(header, 5);
    let s = screen(&term);
    assert!(s[5].contains("Searching Apple Music..."), "{}", s[5]);
    assert!(!s[(H - 1) as usize].contains("Apple Music"), "not on the status line: {}", s[(H - 1) as usize]);
    let title_x = s[5].find("Apple Music").unwrap() as u16;
    assert_eq!(term.backend().buffer()[(title_x, 5)].fg, Color::Rgb(250, 45, 85));

    // The answer: one of its songs is already in the library results and is not listed twice.
    let mut songs = vec![catalog_song(1)];
    songs.push(prestissimo_apple::Song { catalog_id: Some("lib-0".into()), name: "Neon Rain".into(), ..Default::default() });
    songs.push(catalog_song(2));
    answer(&mut app, &n, "neon", songs);
    assert!(app.take_dirty());
    draw(&mut term, &app);
    let s = screen(&term);
    assert!(s[1].contains("2 songs · 2 on Apple Music"), "{}", s[1]);
    assert!(s[5].contains("Apple Music") && s[5].contains("2 more songs") && !s[5].contains("Searching"), "{}", s[5]);
    assert!(s[6].contains("Songs on Apple Music") && s[6].contains("2 songs"), "{}", s[6]);
    assert!(s[7].contains("Catalogue Find 01") && s[7].contains("Somebody Elsewhere") && s[7].contains("3:21"), "{}", s[7]);
    assert!(s[8].contains("Catalogue Find 02"), "{}", s[8]);
    assert_eq!(s.iter().filter(|l| l.contains("Neon Rain")).count(), 1);
    // Idle afterwards: nothing to redraw.
    app.poll_inbox();
    app.prepare();
    assert!(!app.take_dirty());

    // The cursor goes from the library into the section, stepping over its headers.
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    draw(&mut term, &app);
    let buf = term.backend().buffer();
    assert_eq!(buf[(1, 7)].bg, Color::Rgb(46, 46, 58), "the first Apple Music row is selected");
    assert_ne!(buf[(1, 5)].bg, Color::Rgb(46, 46, 58), "a header never is");
    assert_ne!(buf[(1, 6)].bg, Color::Rgb(46, 46, 58), "a header never is");

    // A query nothing in the library matches: the section is the whole list; a failure shows its
    // short reason in the header, in the warning colour, and never on the status line.
    press(&mut app, KeyCode::Char('x'));
    draw(&mut term, &app);
    assert_eq!(list_row(&term, "Apple Music"), Some(3));
    assert!(screen(&term)[1].contains("none in your library"), "{}", screen(&term)[1]);
    n.send(prestissimo_tui::Update::CatalogFailed { query: "neonx".into(), message: "offline".into() });
    app.poll_inbox();
    draw(&mut term, &app);
    let s = screen(&term);
    assert!(s[3].contains("Apple Music") && s[3].contains("offline") && !s[3].contains("Searching"), "{}", s[3]);
    let x = s[3].find("offline").unwrap() as u16;
    assert_eq!(term.backend().buffer()[(x, 3)].fg, Color::Yellow);
    assert!(!s[(H - 1) as usize].contains("offline"));
    assert_eq!(app.status(), None);
}

#[test]
fn search_keystrokes_with_25_apple_music_songs_shown_stay_within_budget() {
    // First frame with the catalogue search hooked up, from construction.
    let catalog = FakeCatalog::demo(SONGS);
    let t = Instant::now();
    let mut app = new_app(catalog, View::Search);
    let (n, asked) = hook_catalog(&mut app);
    let mut term = terminal();
    draw(&mut term, &app);
    let first = t.elapsed();
    assert!(first < Duration::from_millis(50), "first frame took {first:?}");

    // The keystroke budget, each key a worst case: its library search, its catalogue request,
    // the 25-song answer for it arriving in the same pass, and the frame.
    let catalogue: Vec<prestissimo_apple::Song> = (0..25).map(catalog_song).collect();
    let mut keys: Vec<KeyCode> = Vec::new();
    for text in ["e", "midnight river", "the golden heart", "zzzz qqq", "the zz", "heart qqq", "vol zz"] {
        keys.extend(text.chars().map(KeyCode::Char));
        keys.extend(std::iter::repeat_n(KeyCode::Backspace, text.chars().count()));
    }
    keys.extend("electric blue".chars().map(KeyCode::Char));
    let mut times = Vec::with_capacity(keys.len());
    let mut section_on_screen = 0;
    for code in keys {
        let songs = catalogue.clone();
        let t = Instant::now();
        press(&mut app, code);
        let query = app.search_query().to_string();
        answer(&mut app, &n, &query, songs);
        draw(&mut term, &app);
        times.push(t.elapsed());
        if list_row(&term, "Catalogue Find 00").is_some() {
            section_on_screen += 1;
        }
    }
    let (count, p, worst) = (times.len(), p95(times.clone()), *times.iter().max().unwrap());
    eprintln!("search keystrokes with 25 Apple Music songs: {count}, p95 {p:?}, worst {worst:?}");
    assert!(p < Duration::from_millis(16), "per-keystroke p95 {p:?}");
    assert!(section_on_screen > 10, "the Apple Music rows were drawn on {section_on_screen} frames");
    assert_eq!(app.catalog_results().len(), 25);
    assert!(asked.borrow().len() > 50, "a request per query change: {}", asked.borrow().len());
    assert!(asked.borrow().iter().all(|q| q.trim().chars().count() >= 2));

    // The far end of the list: the last Apple Music song, below 500 library results.
    press(&mut app, KeyCode::Esc);
    let t = Instant::now();
    press(&mut app, KeyCode::Char('G'));
    draw(&mut term, &app);
    let bottom = t.elapsed();
    assert!(bottom < Duration::from_millis(16), "G took {bottom:?}");
    assert!(list_row(&term, "Catalogue Find 24").is_some());
    assert!(!app.wants_tick());
}

// ---- albums in the search view ----

#[test]
fn the_search_view_lists_albums_in_sections_and_opens_one_in_place() {
    let track = |id: &str, name: &str, album: &str, n: u32| prestissimo_apple::Song {
        catalog_id: Some(id.into()),
        name: name.into(),
        artist: "Pink Floyd".into(),
        album: album.into(),
        album_artist: Some("Pink Floyd".into()),
        duration_ms: 240_000,
        track_number: Some(n),
        year: Some(1973),
        ..Default::default()
    };
    let library = vec![
        track("r1", "Speak to Me", "The Dark Side of the Moon", 1),
        track("r2", "Breathe", "The Dark Side of the Moon", 2),
        track("w1", "In the Flesh?", "The Wall", 1),
    ];
    let mut app = new_app(FakeCatalog::new(library), View::Search);
    let (n, _asked) = hook_catalog(&mut app);
    let albums_asked: Asked = Default::default();
    let log = albums_asked.clone();
    app.set_album_fetcher(move |id| log.borrow_mut().push(id));
    let mut term = terminal();
    press(&mut app, KeyCode::Char('/'));
    for c in "pink".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    let animals = prestissimo_apple::Album {
        catalog_id: Some("am1".into()),
        name: "Animals".into(),
        artist: "Pink Floyd".into(),
        year: Some(1977),
        track_count: Some(5),
        ..Default::default()
    };
    answer_found(&mut app, &n, "pink", prestissimo_tui::online::Found { songs: vec![catalog_song(1)], albums: vec![animals], ..Default::default() });
    draw(&mut term, &app);
    let s = screen(&term);
    assert!(s[1].contains("3 songs · 2 albums · 1 artist · 2 on Apple Music"), "{}", s[1]);
    // Three library songs (rows 3 to 5), then the Albums section: name, artist, year, songs.
    assert!(s[5].contains("Speak to Me"), "{}", s[5]);
    assert!(s[6].contains("Albums") && s[6].contains("2 albums") && s[6].contains('─'), "{}", s[6]);
    let title_x = s[6].find("Albums").unwrap() as u16;
    assert_eq!(term.backend().buffer()[(title_x, 6)].fg, Color::Rgb(250, 45, 85));
    for (y, album, songs) in [(7, "The Wall", "1 song"), (8, "The Dark Side of the Moon", "2 songs")] {
        let l = &s[y];
        assert!(l.contains(album) && l.contains("Pink Floyd") && l.contains("1973") && l.trim_end().ends_with(songs), "{l}");
    }
    // The library's artist, then the Apple Music section: its albums, then its song, each under
    // its own header.
    assert!(s[9].contains("Artists") && s[9].contains("1 artist in your library"), "{}", s[9]);
    assert!(s[10].contains("Pink Floyd") && s[10].contains("Artist"), "{}", s[10]);
    assert!(s[11].contains("Apple Music") && s[11].contains("1 more song · 1 album"), "{}", s[11]);
    assert!(s[12].contains("Albums on Apple Music") && s[12].contains("1 album"), "{}", s[12]);
    assert!(s[13].contains("Animals") && s[13].contains("1977") && s[13].trim_end().ends_with("5 songs"), "{}", s[13]);
    assert!(s[14].contains("Songs on Apple Music"), "{}", s[14]);
    assert!(s[15].contains("Catalogue Find 01"), "{}", s[15]);

    // The cursor steps over the Albums header onto the albums.
    press(&mut app, KeyCode::Esc);
    for _ in 0..4 {
        press(&mut app, KeyCode::Down);
    }
    draw(&mut term, &app);
    let buf = term.backend().buffer();
    assert_eq!(buf[(1, 8)].bg, Color::Rgb(46, 46, 58), "The Dark Side of the Moon is selected");
    assert_ne!(buf[(1, 6)].bg, Color::Rgb(46, 46, 58), "a header never is");

    // Enter opens it in place: a breadcrumb, then its tracks like an opened album, under its
    // action line and the column headings; the help bar offers P and S.
    let bottom = |term: &Terminal<TestBackend>| screen(term)[(H - 1) as usize].clone();
    assert!(!bottom(&term).contains("P play all"), "{}", bottom(&term));
    press(&mut app, KeyCode::Enter);
    draw(&mut term, &app);
    let s = screen(&term);
    assert!(s[1].starts_with(" Search › The Dark Side of the Moon · Pink Floyd"), "{}", s[1]);
    assert!(s[2].contains(ui::ACTIONS), "the action line on the first list row: {}", s[2]);
    assert!(s[3].contains("Title") && s[3].contains("Artist"), "{}", s[3]);
    assert!(bottom(&term).contains("P play all  S shuffle all"), "{}", bottom(&term));
    assert_eq!(list_row(&term, "Speak to Me"), Some(4));
    assert_eq!(list_row(&term, "Breathe"), Some(5));
    assert!(list_row(&term, "In the Flesh?").is_none(), "the results are not shown under it");
    // Esc: the results again, the album still selected.
    press(&mut app, KeyCode::Esc);
    draw(&mut term, &app);
    assert!(screen(&term)[1].starts_with(" / pink"), "{}", screen(&term)[1]);
    assert_eq!(term.backend().buffer()[(1, 8)].bg, Color::Rgb(46, 46, 58));

    // An Apple Music album says "Loading..." until its tracks come from the album worker.
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    assert_eq!(*albums_asked.borrow(), ["am1"]);
    draw(&mut term, &app);
    let s = screen(&term);
    assert!(s[1].starts_with(" Search › Animals · Pink Floyd · Apple Music"), "{}", s[1]);
    assert!(find(&term, "Loading...").is_some());
    // Nothing to play yet: no action line, and the help bar does not offer P and S.
    assert!(!s[2].contains(ui::ACTIONS), "{}", s[2]);
    assert!(!bottom(&term).contains("P play all"), "{}", bottom(&term));
    n.send(prestissimo_tui::Update::CatalogAlbumTracks { album_id: "am1".into(), songs: vec![catalog_song(5), catalog_song(6)] });
    app.poll_inbox();
    assert!(app.take_dirty());
    draw(&mut term, &app);
    assert!(find(&term, "Loading...").is_none());
    assert!(screen(&term)[2].contains(ui::ACTIONS), "{}", screen(&term)[2]);
    assert!(bottom(&term).contains("P play all  S shuffle all"), "{}", bottom(&term));
    assert_eq!(list_row(&term, "Catalogue Find 05"), Some(4));
    assert_eq!(list_row(&term, "Catalogue Find 06"), Some(5));
    // Idle afterwards.
    app.poll_inbox();
    app.prepare();
    assert!(!app.take_dirty());
    assert!(!app.wants_tick());
}

// ---- pages of shelves (Home, New, Radio...) and the sidebar ----

/// A made-up Home: a shelf of eight songs, two albums, two stations.
fn shelf_page() -> prestissimo_apple::browse::Page {
    use prestissimo_apple::browse::{Item, Page, Shelf, Station};
    let song = |i: usize| prestissimo_apple::Song {
        catalog_id: Some(format!("s{i}")),
        name: format!("Made Up Song {i}"),
        artist: "Made Up Singer".into(),
        duration_ms: 180_000,
        ..Default::default()
    };
    let album = |i: usize| prestissimo_apple::Album { catalog_id: Some(format!("a{i}")), name: format!("Made Up Album {i}"), artist: "Made Up Band".into(), ..Default::default() };
    let station = |id: &str, name: &str, live: bool| Item::Station(Station { id: id.into(), name: name.into(), live, ..Default::default() });
    Page {
        title: "Home".into(),
        subtitle: "Picked for a made-up listener".into(),
        notes: String::new(),
        shelves: vec![
            Shelf { title: "Top Picks".into(), items: (0..8).map(|i| Item::Song(song(i))).collect() },
            Shelf { title: "Recently Played".into(), items: (0..2).map(|i| Item::Album(album(i))).collect() },
            Shelf { title: "Stations for You".into(), items: vec![station("ra.1", "Made Up Radio", false), station("ra.2", "Made Up Live", true)] },
        ],
    }
}

#[test]
fn a_page_of_shelves_draws_beside_the_sidebar_at_100_columns_and_alone_at_80() {
    use prestissimo_tui::pages::BrowseRequest;
    let selected = Color::Rgb(46, 46, 58);
    let accent = Color::Rgb(250, 45, 85);
    for (w, with_sidebar) in [(100u16, true), (80u16, false)] {
        let h = 30u16;
        let mut app = App::new(FakeCatalog::demo(50), RecordingEngine::default(), Saved { view: View::Home, ..Saved::default() });
        let asked: std::rc::Rc<std::cell::RefCell<Vec<BrowseRequest>>> = Default::default();
        let log = asked.clone();
        app.set_browse_source(move |r| log.borrow_mut().push(r));
        let (n, inbox) = prestissimo_tui::inbox();
        app.set_inbox(inbox);
        app.resize(w, h);
        assert_eq!(app.sidebar_shown(), with_sidebar, "{w} columns");
        assert_eq!(*asked.borrow(), [BrowseRequest::Page("home".into())]);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| ui::render(f, &app)).unwrap();
        assert!(find(&term, "Loading...").is_some(), "{w}: loading first");

        n.send(prestissimo_tui::Update::Page { key: "home".into(), page: Ok(shelf_page()) });
        app.poll_inbox();
        term.draw(|f| ui::render(f, &app)).unwrap();
        let s = screen(&term);
        let x0 = if with_sidebar { prestissimo_tui::sidebar::WIDTH as usize } else { 0 };
        assert!(s[0].contains("1 Home") && s[0].contains("4 Search") && s[0].contains("9 Queue"), "every tab fits: {}", s[0]);
        if with_sidebar {
            assert_eq!(find(&term, "Recently Added"), Some((6, 2)), "the sidebar, under its Library heading");
            assert!(s[5].starts_with(" Library"), "{}", s[5]);
            assert_eq!(term.backend().buffer()[(2, 1)].fg, accent, "Home is where the user is");
            assert_eq!(term.backend().buffer()[(x0 as u16 - 1, 10)].symbol(), "│");
        } else {
            assert!(find(&term, "Recently Added").is_none(), "no sidebar below 100 columns");
        }
        // Columns, not bytes: the sidebar's border is a multi-byte character.
        let from = |l: &str, x: usize| l.chars().skip(x).collect::<String>();
        // The title row, the subtitle, then the shelves: a header, then the cards' two lines.
        assert!(from(&s[1], x0).starts_with(" Home"), "{}", s[1]);
        assert!(from(&s[2], x0).trim_start().starts_with("Picked for a made-up listener"), "{}", s[2]);
        assert_eq!(find(&term, "Top Picks"), Some((4, x0 + 2)));
        assert!(s[4].contains("1 of 8") && s[4].contains('─'), "{}", s[4]);
        assert_eq!(find(&term, "Made Up Song 0"), Some((5, x0 + 2)));
        assert_eq!(find(&term, "Made Up Song 2"), Some((5, x0 + 2 + 48)));
        assert!(find(&term, "Made Up Song 3").is_none(), "three cards fit");
        assert_eq!(find(&term, "Made Up Singer"), Some((6, x0 + 2)));
        assert!(s[5].contains('›'), "more to the right: {}", s[5]);
        let buf = term.backend().buffer();
        assert_eq!(buf[(x0 as u16 + 2, 5)].bg, selected, "the first card is selected");
        assert_ne!(buf[(x0 as u16 + 26, 5)].bg, selected);
        assert_eq!(find(&term, "Recently Played").map(|p| p.0), Some(8));
        assert_eq!(find(&term, "Made Up Radio").map(|p| p.0), Some(13));
        assert_eq!(find(&term, "Live radio").map(|p| p.0), Some(14), "a live station says so");

        // Right along the shelf: it scrolls, with a mark on the left.
        for _ in 0..5 {
            press(&mut app, KeyCode::Right);
        }
        term.draw(|f| ui::render(f, &app)).unwrap();
        let s = screen(&term);
        assert_eq!(find(&term, "Made Up Song 5"), Some((5, x0 + 2 + 48)));
        assert!(find(&term, "Made Up Song 2").is_none());
        assert!(from(&s[5], x0).starts_with('‹'), "{}", s[5]);
        assert!(s[4].contains("6 of 8"), "{}", s[4]);
        // Down: the next shelf is the selected one.
        press(&mut app, KeyCode::Down);
        term.draw(|f| ui::render(f, &app)).unwrap();
        let buf = term.backend().buffer();
        let (y, x) = find(&term, "Recently Played").unwrap();
        assert_eq!(buf[(x as u16, y)].fg, accent);
        let (y, x) = find(&term, "Top Picks").unwrap();
        assert_ne!(buf[(x as u16, y)].fg, accent);
        assert!(app.engine_mut().take_sent().iter().all(|c| matches!(c, Command::SetVolume { .. })), "moving plays nothing");
    }
    // The help bar says what the arrows do on a shelf.
    assert!(ui::hint_line_with(false, true, 500).contains("←/→ move"));
    assert!(!ui::hint_line_with(false, true, 500).contains("seek"));
}
