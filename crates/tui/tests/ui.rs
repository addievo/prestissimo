//! Whole-screen tests on ratatui's TestBackend with a 50,000-song library: the wall-clock budgets
//! the player has to meet, and what the screen shows.

use am_apple::LyricLine;
use am_protocol::{Command, Event};
use am_tui::app::{PlayState, View};
use am_tui::{ui, App, FakeCatalog, RecordingEngine, Saved};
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
    let mut app = App::new(catalog, RecordingEngine::default(), Saved { volume: 0.5, view }).with_seed(5);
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
        let mut app = App::new(catalog, RecordingEngine::default(), Saved { volume: 0.5, view });
        app.resize(W, H);
        let mut term = terminal();
        draw(&mut term, &app);
        let took = t.elapsed();
        eprintln!("first frame ({view:?}, {SONGS} songs, {W}x{H}): {took:?}");
        assert!(took < Duration::from_millis(50), "first frame of {view:?} took {took:?}");
        assert!(find(&term, "amtui").is_some());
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
    assert_eq!(most_results, am_tui::app::SEARCH_LIMIT, "a one-letter query fills the result list");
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
    let rows = am_tui::ui::list_rows(H);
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
    press(&mut app, KeyCode::Char('5'));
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
    use am_tui::Catalog;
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

fn play_first_playable(app: &mut TestApp) -> am_apple::Song {
    press(app, KeyCode::Esc);
    press(app, KeyCode::Char('2'));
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
    assert!(s.iter().skip(3).take(am_tui::ui::list_rows(H)).any(|l| l.contains('▶') && l.contains(&song.name)));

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
        .map(|i| am_apple::Song {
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
    for c in "neon".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    term.draw(|f| ui::render(f, &app)).unwrap();
    let title = &screen(&term)[1];
    assert!(title.starts_with(" / neon"), "{title}");
    assert!(title.contains(" songs"), "{title}");
    term.backend_mut().assert_cursor_position((7, 1));
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('3'));
    draw(&mut term, &app);
    assert!(screen(&term)[0].contains("3 Albums"));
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
