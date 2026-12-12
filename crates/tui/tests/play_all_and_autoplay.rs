//! Play and Shuffle for an opened album or playlist (`P`, `S`), the shuffle key's wording, the
//! help bar, and Autoplay: what the app asks for, when, and what it does with the answer. A fake
//! catalogue and a recording engine; Autoplay's answers go through the real inbox, no network.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use prestissimo_apple::{Playlist, Song};
use prestissimo_protocol::{Command, Event};
use prestissimo_tui::app::{PlayState, View};
use prestissimo_tui::autoplay::{recording_key, Request};
use prestissimo_tui::queue::Repeat;
use prestissimo_tui::{inbox, ui, App, FakeCatalog, Notifier, RecordingEngine, Saved, Update};
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use ratatui::Terminal;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

type TestApp = App<FakeCatalog, RecordingEngine>;

/// Library song `i`: catalogue id `c{i}` (none when not playable), four songs per album.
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

/// 40 songs (song 5 is not playable): albums "Album 0" (songs 0 to 3), "Album 1" (4 to 7) and
/// so on; playlists "Mix" (9, 2, 5, 7, 0, 11), "Gone" (only song 5) and "Long" (all 40).
fn catalog() -> FakeCatalog {
    let songs = (0..40).map(|i| song(i, i != 5)).collect();
    let pl = |name: &str| Playlist { name: name.into(), ..Playlist::default() };
    FakeCatalog::new(songs)
        .with_playlist(pl("Mix"), vec![9, 2, 5, 7, 0, 11])
        .with_playlist(pl("Gone"), vec![5])
        .with_playlist(pl("Long"), (0..40).collect())
}

fn app_on(view: View) -> TestApp {
    app_with(view, Saved::default())
}

fn app_with(view: View, saved: Saved) -> TestApp {
    // No sidebar: these screens are about the lists, at fixed columns.
    let mut app = App::new(catalog(), RecordingEngine::default(), Saved { view, sidebar: false, ..saved }).with_seed(7);
    app.set_rows(10);
    app.engine_mut().take_sent();
    app
}

fn press(app: &mut TestApp, code: KeyCode) {
    // Capitals arrive with Shift, as a terminal sends them.
    let mods = match code {
        KeyCode::Char(c) if c.is_ascii_uppercase() => KeyModifiers::SHIFT,
        _ => KeyModifiers::NONE,
    };
    app.handle_key(KeyEvent::new(code, mods));
    app.prepare();
}

fn ch(app: &mut TestApp, c: char) {
    press(app, KeyCode::Char(c));
}

fn sent(app: &mut TestApp) -> Vec<Command> {
    app.engine_mut().take_sent()
}

fn play(id: &str) -> Command {
    Command::Play { catalog_id: id.into(), position: None }
}

fn prefetch(ids: &[&str]) -> Command {
    Command::Prefetch { catalog_ids: ids.iter().map(|s| s.to_string()).collect() }
}

fn queue_ids(app: &TestApp) -> Vec<String> {
    app.queue().entries().iter().map(|e| e.song.catalog_id.clone().unwrap_or_default()).collect()
}

fn cur(app: &TestApp) -> String {
    app.queue().current().and_then(|s| s.catalog_id.clone()).unwrap_or_default()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// Opens the playlist `name` in the playlists view (closing one already open).
fn open_playlist(app: &mut TestApp, name: &str) {
    ch(app, '8');
    press(app, KeyCode::Esc);
    ch(app, 'g');
    let at = ["Mix", "Gone", "Long"].iter().position(|n| *n == name).unwrap();
    for _ in 0..at {
        ch(app, 'j');
    }
    press(app, KeyCode::Enter);
    assert!(app.list_open(), "{name} is open");
}

/// Opens "Album {n}" in the albums view (closing one already open).
fn open_album(app: &mut TestApp, n: usize) {
    ch(app, '6');
    press(app, KeyCode::Esc);
    ch(app, 'g');
    for _ in 0..n {
        ch(app, 'j');
    }
    press(app, KeyCode::Enter);
    assert!(app.list_open(), "Album {n} is open");
}

const MIX: [&str; 5] = ["c9", "c2", "c7", "c0", "c11"];

// ---- P and S ----

#[test]
fn shift_p_in_an_opened_playlist_turns_shuffle_off_and_plays_it_all_in_order() {
    let mut a = app_on(View::Playlists);
    ch(&mut a, 's');
    assert!(a.queue().shuffle());
    open_playlist(&mut a, "Mix");
    // Wherever the cursor is in the list.
    ch(&mut a, 'j');
    ch(&mut a, 'j');
    sent(&mut a);
    ch(&mut a, 'P');
    assert!(!a.queue().shuffle(), "P turns shuffle off");
    assert_eq!(sent(&mut a), vec![play("c9"), prefetch(&["c2", "c7"])], "from the first playable song");
    assert_eq!(queue_ids(&a), MIX, "every playable song, in the playlist's order");
    assert_eq!(a.queue().pos(), Some(0));
    assert_eq!(a.player().state, PlayState::Loading);
    // Again with shuffle already off: the same.
    ch(&mut a, 'P');
    assert_eq!(queue_ids(&a), MIX);
    assert_eq!(cur(&a), "c9");
}

#[test]
fn shift_s_in_an_opened_playlist_turns_shuffle_on_and_shuffles_it_all_from_a_random_song() {
    let mut a = app_on(View::Playlists);
    open_playlist(&mut a, "Mix");
    sent(&mut a);
    let mut firsts = HashSet::new();
    for _ in 0..24 {
        ch(&mut a, 'S');
        assert!(a.queue().shuffle(), "S turns shuffle on");
        assert_eq!(a.queue().pos(), Some(0), "the first song plays first");
        let first = cur(&a);
        let next: Vec<String> = a.queue().upcoming_ids(2);
        let cmds = sent(&mut a);
        assert_eq!(cmds[0], play(&first));
        // The next two are prefetched (unless they are the ones already prefetched).
        assert!(cmds.len() <= 2, "{cmds:?}");
        if let Some(p) = cmds.get(1) {
            assert_eq!(p, &Command::Prefetch { catalog_ids: next });
        }
        assert_eq!(sorted(queue_ids(&a)), sorted(MIX.map(String::from).to_vec()), "the whole playlist, nothing else");
        firsts.insert(first);
    }
    assert!(firsts.len() > 1, "a random song starts: {firsts:?}");
    assert!(firsts.iter().all(|f| MIX.contains(&f.as_str())));
    // `s` turns shuffle off for the queue: the playlist's order again, still on the same song.
    let playing = cur(&a);
    ch(&mut a, 's');
    assert!(!a.queue().shuffle());
    assert_eq!(queue_ids(&a), MIX);
    assert_eq!(cur(&a), playing);
    assert_eq!(a.status(), Some("Shuffle off"));
}

#[test]
fn p_and_s_in_an_opened_album() {
    let mut a = app_on(View::Albums);
    open_album(&mut a, 1);
    sent(&mut a);
    ch(&mut a, 'P');
    assert_eq!(sent(&mut a), vec![play("c4"), prefetch(&["c6", "c7"])], "song 5 cannot play");
    assert_eq!(queue_ids(&a), ["c4", "c6", "c7"]);
    assert!(!a.queue().shuffle());
    ch(&mut a, 'S');
    assert!(a.queue().shuffle());
    assert_eq!(sorted(queue_ids(&a)), ["c4", "c6", "c7"]);
    let cmds = sent(&mut a);
    assert_eq!(cmds[0], play(&cur(&a)));
    ch(&mut a, 'P');
    assert!(!a.queue().shuffle());
    assert_eq!(queue_ids(&a), ["c4", "c6", "c7"]);
    assert_eq!(cur(&a), "c4");
}

#[test]
fn p_and_s_do_nothing_without_an_opened_list_and_say_so_when_nothing_can_play() {
    for view in [View::Search, View::Songs, View::Albums, View::Playlists, View::Queue] {
        let mut a = app_on(view);
        assert!(!a.list_open());
        ch(&mut a, 'P');
        ch(&mut a, 'S');
        assert!(sent(&mut a).is_empty(), "{view:?}");
        assert!(a.queue().is_empty(), "{view:?}");
        assert!(!a.queue().shuffle(), "{view:?}");
    }
    let mut a = app_on(View::Playlists);
    open_playlist(&mut a, "Gone");
    sent(&mut a);
    ch(&mut a, 'S');
    assert!(sent(&mut a).is_empty());
    assert!(a.queue().is_empty());
    assert!(a.status().unwrap().contains("available"));
    // Leaving the opened list: P is not offered any more.
    press(&mut a, KeyCode::Esc);
    assert!(!a.list_open());
}

#[test]
fn lowercase_s_says_it_shuffles_the_queue() {
    let mut a = app_on(View::Songs);
    ch(&mut a, 's');
    assert_eq!(a.status(), Some("Shuffle on: the queue plays in random order"));
    ch(&mut a, 's');
    assert_eq!(a.status(), Some("Shuffle off"));
}

// ---- the screen ----

fn draw(app: &TestApp, w: u16, h: u16) -> Vec<String> {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| ui::render(f, app)).unwrap();
    let buf = term.backend().buffer();
    (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect()).collect()
}

#[test]
fn an_opened_list_has_its_action_line_on_top_and_keeps_the_selection_visible() {
    let (w, h) = (120u16, 20u16);
    let mut a = app_on(View::Playlists);
    a.resize(w, h);
    open_playlist(&mut a, "Long");
    let s = draw(&a, w, h);
    assert!(s[2].contains("▶ Play (P)   ⤮ Shuffle (S)"), "{}", s[2]);
    assert!(s[3].contains("Title") && s[3].contains("Artist"), "headings under it: {}", s[3]);
    assert!(s[4].contains("Song 000"), "the first song on the next row: {}", s[4]);
    // To the bottom: the last song is on screen, above the footer.
    ch(&mut a, 'G');
    let s = draw(&a, w, h);
    let last = s.iter().position(|l| l.contains("Song 039")).expect("the selected song is visible");
    assert!(last < (h - ui::FOOTER_ROWS) as usize, "row {last}");
    // Up one page and back: never off screen.
    press(&mut a, KeyCode::PageUp);
    press(&mut a, KeyCode::PageDown);
    assert!(draw(&a, w, h).iter().any(|l| l.contains("Song 039")));
    // An album too, and not on the album list itself.
    let mut b = app_on(View::Albums);
    b.resize(w, h);
    assert!(!draw(&b, w, h).iter().any(|l| l.contains("Shuffle (S)")));
    open_album(&mut b, 0);
    assert!(draw(&b, w, h)[2].contains(ui::ACTIONS));
}

#[test]
fn the_help_bar_offers_p_and_s_while_a_list_is_open_and_fits_any_width() {
    let full = "/ search  enter play  space pause  n/p next/prev  ←/→ seek  +/- volume  a add  A next  s shuffle queue  r repeat  o autoplay  l lyrics  . more  m mute  1-9 views  tab sidebar  b sidebar  q quit";
    assert_eq!(ui::hint_line(false, 500), full);
    let open = ui::hint_line(true, 500);
    assert!(open.starts_with("/ search  enter play  P play all  S shuffle all  space pause"), "{open}");
    for max in [20usize, 40, 60, 80, 100, 120, 160, 200] {
        for list_open in [false, true] {
            let line = ui::hint_line(list_open, max);
            let width: usize = line.chars().count();
            assert!(width <= max || !line.contains("  "), "{max}: {line}");
            assert!(line.contains("enter play"), "the last to go: {line}");
            assert_eq!(line.contains("P play all"), list_open && max >= 60, "{max} {list_open}: {line}");
        }
    }
    // Lower-value hints go first.
    let narrow = ui::hint_line(true, 80);
    assert_eq!(narrow, "/ search  enter play  P play all  S shuffle all  space pause  n/p next/prev");
    let closed = ui::hint_line(false, 80);
    assert_eq!(closed, "/ search  enter play  space pause  n/p next/prev  a add  s shuffle queue  q quit");
    assert_eq!(closed.chars().count(), 80, "exactly as wide as it may be");
    assert_eq!(ui::hint_line(false, 79), "/ search  enter play  space pause  n/p next/prev  a add  q quit");

    // On screen: the bottom row.
    let (w, h) = (200u16, 20u16);
    let mut a = app_on(View::Playlists);
    a.resize(w, h);
    let bottom = |a: &TestApp| draw(a, w, h)[(h - 1) as usize].clone();
    assert!(bottom(&a).contains("s shuffle queue") && !bottom(&a).contains("P play all"), "{}", bottom(&a));
    open_playlist(&mut a, "Mix");
    assert!(bottom(&a).contains("P play all  S shuffle all"), "{}", bottom(&a));
    let (w, h) = (64u16, 20u16);
    a.resize(w, h);
    let line = draw(&a, w, h)[(h - 1) as usize].clone();
    assert!(line.contains("P play all") && !line.contains('…'), "dropped, not cut: {line}");
}

// ---- Autoplay ----

type Asked = Rc<RefCell<Vec<Request>>>;

/// Hooks up an Autoplay source that records what it is asked, and an inbox for the answers.
fn hooked(a: &mut TestApp) -> (Asked, Notifier) {
    let asked: Asked = Rc::default();
    let log = asked.clone();
    a.set_autoplay_source(move |r| log.borrow_mut().push(r));
    let (n, inbox) = inbox();
    a.set_inbox(inbox);
    (asked, n)
}

fn seeds(asked: &Asked) -> Vec<String> {
    asked.borrow().iter().map(|r| r.seed.clone()).collect()
}

fn apple(id: &str) -> Song {
    Song { catalog_id: Some(id.into()), name: format!("Apple {id}"), artist: "Someone Like".into(), duration_ms: 190_000, ..Song::default() }
}

fn answer(a: &mut TestApp, n: &Notifier, seed: &str, songs: Vec<Song>) {
    n.send(Update::AutoplaySongs { seed: seed.into(), songs });
    a.poll_inbox();
}

fn ended(a: &mut TestApp, id: &str) {
    a.on_engine_event(Event::Ended { catalog_id: id.into() });
}

fn playing(a: &mut TestApp, id: &str) {
    a.on_engine_event(Event::Playing { catalog_id: id.into(), position: 0.0, duration: 200.0, first_audio_ms: Some(70) });
}

/// Album 0 (c0 to c3) playing from c0, Autoplay hooked up.
fn album_playing() -> (TestApp, Asked, Notifier) {
    let mut a = app_on(View::Albums);
    let (asked, n) = hooked(&mut a);
    open_album(&mut a, 0);
    ch(&mut a, 'P');
    sent(&mut a);
    (a, asked, n)
}

/// Plays on until the album's last song (c3) has started.
fn to_the_last_song(a: &mut TestApp) {
    for id in ["c0", "c1", "c2"] {
        playing(a, id);
        ended(a, id);
    }
    assert_eq!(cur(a), "c3");
}

#[test]
fn autoplay_is_asked_once_when_the_last_song_starts_and_its_songs_follow_the_queue() {
    let (mut a, asked, n) = album_playing();
    assert!(a.autoplay_on(), "on by default");
    playing(&mut a, "c0");
    ended(&mut a, "c0");
    ended(&mut a, "c1");
    assert!(asked.borrow().is_empty(), "not before the last song");
    ended(&mut a, "c2");
    assert_eq!(cur(&a), "c3");
    assert_eq!(seeds(&asked), ["c3"], "asked as the last song starts, before it plays a second");
    let exclude = asked.borrow()[0].exclude.clone();
    assert!(["c0", "c1", "c2", "c3"].iter().all(|id| exclude.contains(*id)), "the queue and what played: {exclude:?}");
    // Its reports, keys and polls never ask again.
    playing(&mut a, "c3");
    a.on_engine_event(Event::Position { catalog_id: "c3".into(), position: 5.0, duration: 200.0 });
    ch(&mut a, 'j');
    a.poll_inbox();
    assert_eq!(asked.borrow().len(), 1);
    sent(&mut a);

    // The answer: songs already queued or played, duplicates and unplayable ones are dropped.
    let unplayable = Song { catalog_id: None, ..apple("x") };
    answer(&mut a, &n, "c3", vec![apple("a1"), apple("c1"), apple("a2"), apple("a1"), unplayable, apple("c3")]);
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "a1", "a2"]);
    let flags: Vec<bool> = a.queue().entries().iter().map(|e| e.autoplay).collect();
    assert_eq!(flags, [false, false, false, false, true, true]);
    assert_eq!(sent(&mut a), vec![prefetch(&["a1", "a2"])], "prefetched like any queued song, for the gapless handover");
    assert_eq!(cur(&a), "c3", "nothing interrupted");

    // The song ends: the next one starts as usual.
    ended(&mut a, "c3");
    assert_eq!(cur(&a), "a1");
    assert_eq!(sent(&mut a), vec![play("a1"), prefetch(&["a2"])]);
    // a2 is last now: asked again, for it.
    ended(&mut a, "a1");
    assert_eq!(seeds(&asked), ["c3", "a2"]);
    assert!(asked.borrow()[1].exclude.contains("a1"));
}

#[test]
fn stale_and_repeated_answers_are_ignored() {
    let (mut a, asked, n) = album_playing();
    to_the_last_song(&mut a);
    answer(&mut a, &n, "c2", vec![apple("z1")]);
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3"], "an answer for another seed");
    answer(&mut a, &n, "c3", vec![apple("a1")]);
    answer(&mut a, &n, "c3", vec![apple("a9")]);
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "a1"], "the same seed answered twice counts once");
    ended(&mut a, "c3");
    assert_eq!(seeds(&asked), ["c3", "a1"]);
    answer(&mut a, &n, "c3", vec![apple("a7")]);
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "a1"], "an earlier seed's answer after a newer request");

    // The user played something else meanwhile: the answer no longer fits the queue.
    let (mut b, asked, n) = album_playing();
    to_the_last_song(&mut b);
    open_album(&mut b, 2);
    ch(&mut b, 'P');
    answer(&mut b, &n, "c3", vec![apple("a1")]);
    assert_eq!(queue_ids(&b), ["c8", "c9", "c10", "c11"]);
    assert_eq!(seeds(&asked), ["c3"]);
}

#[test]
fn not_asked_with_repeat_on_or_autoplay_off() {
    for repeat in [Repeat::All, Repeat::One] {
        let (mut a, asked, _n) = album_playing();
        while a.repeat() != repeat {
            ch(&mut a, 'r');
        }
        // On to the last song (`n` moves on with repeat one too).
        for _ in 0..3 {
            ch(&mut a, 'n');
        }
        assert_eq!(cur(&a), "c3");
        playing(&mut a, "c3");
        assert!(asked.borrow().is_empty(), "repeat {repeat:?}: the queue never runs out");
        // Repeat off on the last song: asked now.
        while a.repeat() != Repeat::Off {
            ch(&mut a, 'r');
        }
        assert_eq!(seeds(&asked), ["c3"], "repeat {repeat:?} turned off");
    }

    let (mut a, asked, _n) = album_playing();
    ch(&mut a, 'o');
    assert!(!a.autoplay_on());
    assert!(a.status().unwrap().starts_with("Autoplay off"));
    assert!(!a.saved().autoplay, "saved with the volume and view");
    to_the_last_song(&mut a);
    assert!(asked.borrow().is_empty());
    sent(&mut a);
    ended(&mut a, "c3");
    assert_eq!(a.player().state, PlayState::Stopped, "the queue ends as before");
    assert!(sent(&mut a).is_empty());

    // Started with Autoplay off (from the saved state): not asked; `o` turns it on.
    let mut b = app_with(View::Albums, Saved { autoplay: false, ..Saved::default() });
    assert!(!b.autoplay_on());
    let (asked, _n) = hooked(&mut b);
    open_album(&mut b, 0);
    ch(&mut b, 'P');
    to_the_last_song(&mut b);
    assert!(asked.borrow().is_empty());
    ch(&mut b, 'o');
    assert!(b.autoplay_on() && b.saved().autoplay);
    assert_eq!(seeds(&asked), ["c3"], "turned on while the last song plays: asked at once");
}

#[test]
fn another_release_of_a_queued_or_played_song_is_left_out() {
    let mut a = app_on(View::Albums);
    let (asked, n) = hooked(&mut a);
    // Album 2 plays first ("Song 008" by Artist 2 among it), then Album 0 replaces it.
    open_album(&mut a, 2);
    ch(&mut a, 'P');
    open_album(&mut a, 0);
    ch(&mut a, 'P');
    sent(&mut a);
    to_the_last_song(&mut a);
    assert_eq!(seeds(&asked), ["c3"]);
    let recordings = asked.borrow()[0].exclude_recordings.clone();
    for (name, artist) in [("Song 003", "Artist 0"), ("Song 001", "Artist 1"), ("Song 008", "Artist 2")] {
        assert!(recordings.contains(&recording_key(name, artist).unwrap()), "{name}: the seed, the queue and what played");
    }
    // The answer holds the seed, a queued song and a played one as other releases (other ids),
    // and one of its own songs twice.
    let release = |id: &str, name: &str, artist: &str| Song { catalog_id: Some(id.into()), name: name.into(), artist: artist.into(), duration_ms: 1, ..Song::default() };
    answer(
        &mut a,
        &n,
        "c3",
        vec![
            release("gh3", "Song 003", "Artist 0"),
            apple("a1"),
            release("gh1", "song 001", "ARTIST 1"),
            release("gh8", "Song 008!", "Artist 2"),
            release("a1-live", "Apple a1", "Someone Like"),
            release("cover3", "Song 003", "Somebody Else"),
            apple("a2"),
        ],
    );
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "a1", "cover3", "a2"], "a cover is another recording");
}

#[test]
fn a_list_played_again_asks_autoplay_again() {
    // Answered, then the album played again from the start: its last song is asked about again.
    let (mut a, asked, n) = album_playing();
    to_the_last_song(&mut a);
    answer(&mut a, &n, "c3", vec![apple("a1")]);
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "a1"]);
    ch(&mut a, 'P');
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3"], "the album again, Autoplay's song gone");
    to_the_last_song(&mut a);
    assert_eq!(seeds(&asked), ["c3", "c3"]);
    answer(&mut a, &n, "c3", vec![apple("a1"), apple("a5")]);
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "a1", "a5"]);

    // An empty answer, playback ended; later the album again: asked again.
    let (mut b, asked, n) = album_playing();
    to_the_last_song(&mut b);
    answer(&mut b, &n, "c3", Vec::new());
    ended(&mut b, "c3");
    assert_eq!(b.player().state, PlayState::Stopped);
    ch(&mut b, 'P');
    to_the_last_song(&mut b);
    assert_eq!(seeds(&asked), ["c3", "c3"]);

    // Played again while the first answer was on its way: that answer was for the old queue.
    let (mut c, asked, n) = album_playing();
    to_the_last_song(&mut c);
    ch(&mut c, 'P');
    answer(&mut c, &n, "c3", vec![apple("a1")]);
    assert_eq!(queue_ids(&c), ["c0", "c1", "c2", "c3"]);
    to_the_last_song(&mut c);
    assert_eq!(seeds(&asked), ["c3", "c3"]);
    answer(&mut c, &n, "c3", vec![apple("a1")]);
    assert_eq!(queue_ids(&c), ["c0", "c1", "c2", "c3", "a1"]);
    // Its own reports still never ask twice.
    playing(&mut c, "c3");
    assert_eq!(seeds(&asked), ["c3", "c3"]);
}

#[test]
fn a_late_answer_never_starts_playback_after_a_fatal_error() {
    use std::cell::Cell;
    let (mut a, _asked, n) = album_playing();
    let opened = Rc::new(Cell::new(0));
    {
        let opened = opened.clone();
        a.set_sign_in(move || opened.set(opened.get() + 1));
    }
    to_the_last_song(&mut a);
    ended(&mut a, "c3");
    assert_eq!(a.player().state, PlayState::Stopped);
    // Something (the highlight prefetch, say) finds the token refused: Apple's sign-in window
    // opens, and the user closes it unsigned.
    let refused = || Event::Error { catalog_id: None, message: prestissimo_protocol::SIGN_IN_REFUSED.into(), fatal: true };
    a.on_engine_event(refused());
    assert_eq!(opened.get(), 1);
    n.send(Update::SignInFinished(prestissimo_tui::signin::Finished::Declined));
    a.poll_inbox();
    sent(&mut a);
    // Autoplay's answer comes late: its songs wait in the queue, nothing plays by itself.
    answer(&mut a, &n, "c3", vec![apple("a1"), apple("a2")]);
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "a1", "a2"]);
    assert!(sent(&mut a).is_empty(), "nothing goes to the engine until the user plays");
    assert_eq!(a.player().state, PlayState::Stopped);
    // The user declined and has played nothing since: another refusal stays quiet.
    a.on_engine_event(refused());
    assert_eq!(opened.get(), 1, "the sign-in window never opens again unasked");
}

#[test]
fn an_empty_or_failed_answer_ends_playback_as_before() {
    let (mut a, _asked, n) = album_playing();
    to_the_last_song(&mut a);
    answer(&mut a, &n, "c3", Vec::new());
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3"]);
    sent(&mut a);
    ended(&mut a, "c3");
    assert_eq!(a.player().state, PlayState::Stopped);
    assert!(sent(&mut a).is_empty());
    assert!(!a.wants_tick());
}

#[test]
fn a_late_answer_plays_on_unless_the_user_played_something_first() {
    let (mut a, _asked, n) = album_playing();
    to_the_last_song(&mut a);
    sent(&mut a);
    ended(&mut a, "c3");
    assert_eq!(a.player().state, PlayState::Stopped);
    answer(&mut a, &n, "c3", vec![apple("a1"), apple("a2")]);
    assert_eq!(cur(&a), "a1");
    assert_eq!(sent(&mut a), vec![play("a1"), prefetch(&["a2"])]);
    assert_eq!(a.player().state, PlayState::Loading);

    let (mut b, _asked, n) = album_playing();
    to_the_last_song(&mut b);
    ended(&mut b, "c3");
    ch(&mut b, ' '); // plays c3 again
    assert_eq!(cur(&b), "c3");
    sent(&mut b);
    answer(&mut b, &n, "c3", vec![apple("a1"), apple("a2")]);
    assert_eq!(cur(&b), "c3", "the user's choice stands");
    assert_eq!(sent(&mut b), vec![prefetch(&["a1", "a2"])], "and the songs follow it");
}

#[test]
fn turning_autoplay_off_drops_the_songs_still_to_come() {
    let (mut a, asked, n) = album_playing();
    to_the_last_song(&mut a);
    answer(&mut a, &n, "c3", vec![apple("a1"), apple("a2")]);
    sent(&mut a);
    ch(&mut a, 'o');
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3"]);
    assert_eq!(sent(&mut a), vec![prefetch(&[])]);
    // On again, still on the last song: asked afresh.
    ch(&mut a, 'o');
    assert_eq!(seeds(&asked), ["c3", "c3"]);
    assert!(a.status().unwrap().starts_with("Autoplay on"));
}

#[test]
fn the_users_songs_go_before_autoplays() {
    let (mut a, _asked, n) = album_playing();
    to_the_last_song(&mut a);
    answer(&mut a, &n, "c3", vec![apple("a1"), apple("a2")]);
    // `a` on a song in the opened album (Album 0 is still open).
    ch(&mut a, 'g');
    ch(&mut a, 'a');
    assert_eq!(queue_ids(&a), ["c0", "c1", "c2", "c3", "c0", "a1", "a2"]);
}

#[test]
fn the_queue_shows_autoplay_songs_under_their_header_and_the_bar_says_autoplay() {
    let (w, h) = (120u16, 24u16);
    let (mut a, _asked, n) = album_playing();
    a.resize(w, h);
    to_the_last_song(&mut a);
    let s = draw(&a, w, h);
    let bar = &s[(h - 3) as usize];
    assert!(bar.contains("autoplay") && bar.contains("vol 50%"), "{bar}");
    assert!(!s.iter().any(|l| l.contains("Autoplay ")), "no header without Autoplay songs");
    answer(&mut a, &n, "c3", vec![apple("a1"), apple("a2")]);
    ch(&mut a, '9');
    let s = draw(&a, w, h);
    let row = |needle: &str| s.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle} on screen:\n{}", s.join("\n")));
    let header = row("Autoplay  ");
    assert_eq!(row("Song 003") + 1, header, "the header sits between the queue and Autoplay's songs");
    assert_eq!(row("Apple a1"), header + 1);
    assert_eq!(row("Apple a2"), header + 2);
    // Autoplay off: no word in the bar.
    ch(&mut a, 'o');
    let bar = draw(&a, w, h)[(h - 3) as usize].clone();
    assert!(!bar.contains("autoplay"), "{bar}");
}

/// The rows of the list area whose background is the selection's.
fn selected_rows(app: &TestApp, w: u16, h: u16) -> Vec<(u16, String)> {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| ui::render(f, app)).unwrap();
    let buf = term.backend().buffer();
    (ui::HEADER_ROWS..h - ui::FOOTER_ROWS)
        .filter(|&y| buf[(1, y)].bg == Color::Rgb(46, 46, 58))
        .map(|y| (y, (0..w).map(|x| buf[(x, y)].symbol()).collect()))
        .collect()
}

#[test]
fn a_long_queue_with_autoplay_songs_keeps_the_selected_song_on_screen() {
    let (w, h) = (120u16, 16u16);
    let mut a = app_on(View::Playlists);
    let (asked, n) = hooked(&mut a);
    a.resize(w, h);
    open_playlist(&mut a, "Long");
    for _ in 0..30 {
        ch(&mut a, 'j');
    }
    press(&mut a, KeyCode::Enter); // songs 30 to 39 queued; Autoplay waits for the last
    assert!(asked.borrow().is_empty());
    for _ in 0..9 {
        ch(&mut a, 'n');
    }
    assert_eq!(seeds(&asked), ["c39"]);
    answer(&mut a, &n, "c39", (0..30).map(|i| apple(&format!("a{i:02}"))).collect());
    assert_eq!(a.queue().len(), 40);
    ch(&mut a, '9');
    ch(&mut a, 'g');
    // Down through the whole queue, past the header: the selected song is always on screen,
    // and it is the song the cursor is on.
    for i in 0..45usize {
        let rows = selected_rows(&a, w, h);
        assert_eq!(rows.len(), 1, "step {i}: one selected row on screen");
        let want = a.queue().get(i.min(39)).unwrap().name.clone();
        assert!(rows[0].1.contains(&want), "step {i}: {:?} is not {want}", rows[0].1);
        ch(&mut a, 'j');
    }
    // And back up to the top.
    for i in (0..40usize).rev() {
        ch(&mut a, 'k');
        let rows = selected_rows(&a, w, h);
        let want = a.queue().get(i.saturating_sub(1)).unwrap().name.clone();
        assert!(rows.len() == 1 && rows[0].1.contains(&want), "up {i}: {rows:?}, want {want}");
    }
}

/// The largest plausible queue: a whole 50,000-song library played through to its last song.
/// Asking Autoplay builds its exclusions from the whole queue, the answer is checked against it,
/// and the queue view finds where Autoplay's songs start: each stays well inside a frame's time.
#[test]
fn budget_autoplay_over_a_50000_song_queue() {
    use std::time::{Duration, Instant};
    const N: usize = 50_000;
    let songs: Vec<Song> = (0..N).map(|i| song(i, true)).collect();
    let catalog = FakeCatalog::new(songs).with_playlist(Playlist { name: "All".into(), ..Playlist::default() }, (0..N).collect());
    let mut a = App::new(catalog, RecordingEngine::default(), Saved { view: View::Playlists, ..Saved::default() }).with_seed(3);
    let (w, h) = (200u16, 60u16);
    a.resize(w, h);
    let (asked, notifier) = hooked(&mut a);
    press(&mut a, KeyCode::Enter);
    ch(&mut a, 'P');
    assert_eq!(a.queue().len(), N);
    assert!(asked.borrow().is_empty());
    ch(&mut a, '9');
    ch(&mut a, 'G');
    let last = a.queue().entries().last().unwrap().song.catalog_id.clone().unwrap();
    let t = Instant::now();
    press(&mut a, KeyCode::Enter); // the last song starts: Autoplay is asked
    let ask = t.elapsed();
    assert_eq!(cur(&a), last);
    assert_eq!(seeds(&asked), [last.clone()]);
    assert_eq!(asked.borrow()[0].exclude.len(), N, "the whole queue is left out");
    let found: Vec<Song> = (0..20).map(|i| apple(&format!("a{i:02}"))).chain([apple("c7")]).collect();
    let t = Instant::now();
    answer(&mut a, &notifier, &last, found);
    let apply = t.elapsed();
    assert_eq!(a.queue().len(), N + 20, "c7 is queued already");
    ch(&mut a, 'j');
    let t = Instant::now();
    let s = draw(&a, w, h);
    let frame = t.elapsed();
    assert!(s.iter().any(|l| l.contains("Autoplay  ")) && s.iter().any(|l| l.contains("Apple a00")), "{}", s.join("\n"));
    eprintln!("Autoplay over {N} songs: ask {ask:?}, answer {apply:?}, queue frame {frame:?}");
    assert!(ask < Duration::from_millis(100), "asking took {ask:?}");
    assert!(apply < Duration::from_millis(100), "taking the answer took {apply:?}");
    assert!(frame < Duration::from_millis(100), "the queue frame took {frame:?}");
}
