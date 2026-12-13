//! End to end through the real stack: the app's own logic (no terminal), the synced SQLite
//! library, and the real `prestissimo-engine` process, at volume 0. Needs the Apple Music token, the
//! network and an active audio output, so it runs only by hand:
//!
//!   .\build.ps1 build --release -p prestissimo-engine
//!   .\build.ps1 test --release -p prestissimo-tui --test e2e_real_engine -- --ignored --nocapture
//!
//! Prints timings only (never lyrics or library contents beyond the queried word).

use prestissimo_tui::app::search::Section;
use prestissimo_tui::app::{CatalogState, PlayState};
use prestissimo_tui::{App, ProcessEngine, Saved, View};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::{Duration, Instant};

fn press<C: prestissimo_tui::Catalog, E: prestissimo_tui::EngineLink>(app: &mut App<C, E>, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    app.prepare();
}

/// Runs the app's event handling until `done` holds or `limit` passes; returns the time taken.
fn pump<C: prestissimo_tui::Catalog, E: prestissimo_tui::EngineLink>(
    app: &mut App<C, E>,
    limit: Duration,
    mut done: impl FnMut(&App<C, E>) -> bool,
) -> Option<Duration> {
    let t = Instant::now();
    while t.elapsed() < limit {
        app.poll_engine();
        app.poll_inbox();
        app.prepare();
        app.run_deferred();
        if done(app) {
            return Some(t.elapsed());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

#[test]
#[ignore = "real engine, network, token and audio output: run by hand"]
fn launch_search_play_next_quit_with_the_real_engine() {
    let engine_exe = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/prestissimo-engine.exe");
    assert!(engine_exe.exists(), "build prestissimo-engine first: {}", engine_exe.display());
    std::env::set_var("PRESTISSIMO_ENGINE", &engine_exe);
    let library = prestissimo_library::open(&prestissimo_library::default_path()).expect("library");
    let songs = library.song_count().expect("count");
    assert!(songs > 0, "sync the library first");
    // A query from the library itself: the first word of the first playable song's artist.
    let first = library
        .songs(prestissimo_library::SongSort::Name, 0, 500)
        .unwrap()
        .into_iter()
        .find(|s| s.catalog_id.is_some())
        .expect("a playable song");
    let query: String = first.artist.split_whitespace().next().unwrap_or("a").to_lowercase();

    let launched = Instant::now();
    let mut app = App::new(library, ProcessEngine::new().unwrap(), Saved { volume: 0.0, view: View::Search, ..Saved::default() });
    app.set_rows(30);
    app.enable_auto_warm();
    app.enable_highlight_prefetch();
    let up = pump(&mut app, Duration::from_secs(30), |a| a.engine_alive()).expect("engine came up");
    println!("engine up {} ms after launch ({songs} songs in the library)", up.as_millis());

    // Search like a person: type, look at the results for a moment, Enter.
    press(&mut app, KeyCode::Char('/')); // into the search box
    for c in query.chars() {
        press(&mut app, KeyCode::Char(c));
    }
    assert!(!app.search_results().is_empty(), "no results for {query:?}");
    println!("search {query:?}: {} results", app.search_results().len());
    let _ = pump(&mut app, Duration::from_millis(1500), |_| false); // reading the results
    let t = Instant::now();
    press(&mut app, KeyCode::Enter);
    let first_play = pump(&mut app, Duration::from_secs(30), |a| a.player().state == PlayState::Playing || a.player().no_output);
    assert!(
        !app.player().no_output,
        "no audio output is active (connect headphones or wake a monitor with speakers), so nothing can play"
    );
    let first_play = first_play.unwrap_or_else(|| panic!("the chosen song did not play; status: {:?}", app.status()));
    let playing = app.queue().current().and_then(|s| s.catalog_id.clone()).unwrap();
    println!(
        "Enter -> playing: {} ms (launch -> audio {} ms)",
        first_play.as_millis(),
        launched.elapsed().as_millis() - (t.elapsed().as_millis() - first_play.as_millis())
    );

    // Next track: the queue's next song was prefetched and pre-built while this one played.
    let _ = pump(&mut app, Duration::from_secs(3), |_| false);
    press(&mut app, KeyCode::Char('n'));
    let next = pump(&mut app, Duration::from_secs(15), |a| {
        a.player().state == PlayState::Playing && a.queue().current().and_then(|s| s.catalog_id.as_deref()) != Some(&playing)
    })
    .unwrap_or_else(|| {
        panic!(
            "the next song did not play: state {:?}, current is the first song: {}, status {:?}",
            app.player().state,
            app.queue().current().and_then(|s| s.catalog_id.as_deref()) == Some(&playing),
            app.status()
        )
    });
    println!("n -> next song playing: {} ms", next.as_millis());

    // The song runs out: the next one starts by itself (jump to 3 s before the end and wait).
    let before_end = app.queue().current().and_then(|s| s.catalog_id.clone()).unwrap();
    let length = app.player().duration;
    assert!(length > 10.0, "song length {length}");
    let _ = app.handle_control(prestissimo_protocol::control::ControlRequest::Seek { seconds: length - 3.0 });
    let advanced = pump(&mut app, Duration::from_secs(20), |a| {
        a.player().state == PlayState::Playing && a.queue().current().and_then(|s| s.catalog_id.as_deref()) != Some(&before_end)
    })
    .unwrap_or_else(|| panic!("the next song did not start by itself after the end: state {:?}, status {:?}", app.player().state, app.status()));
    println!("song ran out -> next song playing by itself: {} ms after the jump (incl. the last 3 s)", advanced.as_millis());

    // Pause and resume.
    press(&mut app, KeyCode::Char(' '));
    let paused = pump(&mut app, Duration::from_secs(5), |a| a.player().state == PlayState::Paused).expect("paused");
    let _ = pump(&mut app, Duration::from_millis(500), |_| false);
    press(&mut app, KeyCode::Char(' '));
    let resumed = pump(&mut app, Duration::from_secs(5), |a| a.player().state == PlayState::Playing).expect("resumed");
    println!("pause {} ms, resume {} ms", paused.as_millis(), resumed.as_millis());

    press(&mut app, KeyCode::Char('q'));
    assert!(app.should_quit());
    println!("total {} ms", launched.elapsed().as_millis());
}

#[test]
#[ignore = "real engine, network, token and audio output: run by hand"]
fn catalogue_search_finds_and_plays_a_song_from_apple_music() {
    let engine_exe = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/prestissimo-engine.exe");
    assert!(engine_exe.exists(), "build prestissimo-engine first: {}", engine_exe.display());
    std::env::set_var("PRESTISSIMO_ENGINE", &engine_exe);
    let library = prestissimo_library::open(&prestissimo_library::default_path()).expect("library");
    let (notifier, inbox) = prestissimo_tui::inbox();
    let mut app = App::new(library, ProcessEngine::new().unwrap(), Saved { volume: 0.0, view: View::Search, ..Saved::default() });
    app.set_inbox(inbox);
    let online = prestissimo_tui::online::start(notifier);
    app.set_catalog_search(move |q| {
        let _ = online.send(q);
    });
    app.set_rows(40);
    app.enable_auto_warm();
    app.enable_highlight_prefetch();

    // A piece unlikely to be in a personal library.
    let query = "eine kleine nachtmusik allegro";
    press(&mut app, KeyCode::Char('/')); // into the search box
    for c in query.chars() {
        press(&mut app, KeyCode::Char(c));
    }
    let typed = Instant::now();
    let answered = pump(&mut app, Duration::from_secs(20), |a| matches!(a.catalog_state(), CatalogState::Ready | CatalogState::Failed(_)))
        .expect("the Apple Music section answered");
    if let CatalogState::Failed(why) = app.catalog_state() {
        panic!("catalogue search failed: {why}");
    }
    let library_hits = app.search_results().len();
    let catalogue = app.catalog_results().to_vec();
    assert!(!catalogue.is_empty(), "Apple Music found nothing for {query:?}");
    println!(
        "Apple Music section: {} songs {} ms after the last key (library: {library_hits} songs)",
        catalogue.len(),
        answered.as_millis()
    );
    let _ = typed;

    // Down past Top Results and the library's sections onto Apple Music's first song, rest a
    // moment, Enter.
    for _ in 0..500 {
        if app.search_cursor_section() == Some(Section::CatalogSongs) {
            break;
        }
        press(&mut app, KeyCode::Down);
    }
    assert_eq!(app.search_cursor_section(), Some(Section::CatalogSongs), "the cursor reaches Apple Music's songs");
    let _ = pump(&mut app, Duration::from_millis(1500), |_| false);
    let t = Instant::now();
    press(&mut app, KeyCode::Enter);
    let played = pump(&mut app, Duration::from_secs(30), |a| a.player().state == PlayState::Playing)
        .unwrap_or_else(|| panic!("the Apple Music song did not play: {:?}", app.status()));
    let now = app.queue().current().and_then(|s| s.catalog_id.clone());
    assert_eq!(now, catalogue[0].catalog_id, "the song under the cursor is the one that plays");
    assert!(app.queue().len() >= catalogue.len(), "the rest of the section is queued after it");
    let _ = t;
    println!("Enter on an Apple Music song (cursor rested on it) -> playing: {} ms", played.as_millis());
    press(&mut app, KeyCode::Char('q'));
    assert!(app.should_quit());
}
