//! Library artist and playlist search by name: which names count as the library's artists, the
//! folding (case and diacritics aside, a term starts a word), following syncs, and the largest
//! plausible library searched without errors.

mod common;

use std::time::{Duration, Instant};

use prestissimo_library::{fold, Library, Playlist, Song};
use common::*;

fn sync(lib: &mut Library, source: &FakeSource) {
    lib.sync(source, &mut |_| {}).expect("sync");
}

fn artists(lib: &Library, query: &str) -> Vec<String> {
    lib.search_artists(query, 25).unwrap().into_iter().map(|a| a.name).collect()
}

fn playlists(lib: &Library, query: &str) -> Vec<String> {
    lib.search_playlists(query, 25).unwrap().into_iter().map(|p| p.name).collect()
}

fn with_album_artist(mut s: Song, album_artist: &str) -> Song {
    s.album_artist = Some(album_artist.to_string());
    s
}

fn library() -> FakeSource {
    FakeSource {
        songs: vec![
            song("1", "Halo", "Beyonc\u{e9}", "I Am... Sasha Fierce"),
            song("2", "Crazy in Love", "BEYONCE", "Dangerously in Love"),
            song("3", "Crazy in Love (Remix)", "Beyonc\u{e9}", "Dangerously in Love"),
            with_album_artist(song("4", "Hopp\u{ed}polla", "Sigur R\u{f3}s", "Takk..."), "Sigur R\u{f3}s"),
            // A compilation's song goes under its album artist.
            with_album_artist(song("5", "Ace of Spades", "Mot\u{f6}rhead", "Now That's Loud"), "Various Artists"),
            song("6", "Thunderstruck", "AC/DC", "The Razors Edge"),
        ],
        albums: vec![album("1", "Homogenic", "Bj\u{f6}rk", Some(1997))],
        playlists: vec![playlist("1", "Late Night Drive"), playlist("2", "Caf\u{e9} Mornings"), playlist("3", "Night Shift")],
        tracks: vec![Vec::new(), Vec::new(), Vec::new()],
        ..FakeSource::default()
    }
}

#[test]
fn artists_are_the_names_songs_and_albums_go_under_found_case_and_accents_aside() {
    let _g = serial();
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &library());
    // Three spellings, one artist, spelt as most songs spell it.
    assert_eq!(artists(&lib, "beyonce"), ["Beyonc\u{e9}"]);
    assert_eq!(artists(&lib, "BEYONC\u{c9}"), ["Beyonc\u{e9}"]);
    assert_eq!(artists(&lib, "ros"), ["Sigur R\u{f3}s"]);
    assert_eq!(artists(&lib, "bjork"), ["Bj\u{f6}rk"], "an album's artist");
    assert_eq!(artists(&lib, "acdc"), ["AC/DC"]);
    assert_eq!(artists(&lib, "various"), ["Various Artists"]);
    assert!(artists(&lib, "motorhead").is_empty(), "the compilation's song goes under its album artist");
    assert!(artists(&lib, "eyonce").is_empty(), "a term starts a word");
    assert!(artists(&lib, "").is_empty());
    let a = &lib.search_artists("sigur", 5).unwrap()[0];
    assert_eq!((a.catalog_id.as_deref(), a.library_id.as_deref()), (None, None), "names only: the mirror holds no artist ids");
    assert!(lib.search_artists("sigur", 0).unwrap().is_empty());
}

#[test]
fn playlists_are_found_by_every_word_of_their_name() {
    let _g = serial();
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &library());
    assert_eq!(playlists(&lib, "night"), ["Night Shift", "Late Night Drive"], "shorter names first");
    assert_eq!(playlists(&lib, "NIGHT late"), ["Late Night Drive"]);
    assert_eq!(playlists(&lib, "cafe"), ["Caf\u{e9} Mornings"]);
    assert!(playlists(&lib, "drive shift").is_empty(), "every term counts");
    let p: Playlist = lib.search_playlists("shift", 1).unwrap().remove(0);
    assert_eq!(p.library_id.as_deref(), Some("p.3"), "the playlist as the library holds it");
    assert!(p.can_edit);
}

#[test]
fn name_search_follows_every_sync_on_this_connection_and_on_another() {
    let _g = serial();
    let db = TempDb::new("name-search");
    let mut writer = Library::open(db.path()).unwrap();
    sync(&mut writer, &library());
    let reader = Library::open(db.path()).unwrap();
    assert_eq!(artists(&reader, "bey"), ["Beyonc\u{e9}"]);
    assert_eq!(playlists(&writer, "late"), ["Late Night Drive"]);
    let next = FakeSource {
        songs: vec![song("9", "New Song", "Fresh Face", "Debut")],
        playlists: vec![playlist("9", "Brand New")],
        tracks: vec![Vec::new()],
        ..FakeSource::default()
    };
    sync(&mut writer, &next);
    for lib in [&writer, &reader] {
        assert!(artists(lib, "bey").is_empty());
        assert_eq!(artists(lib, "fresh"), ["Fresh Face"]);
        assert!(playlists(lib, "late").is_empty());
        assert_eq!(playlists(lib, "brand"), ["Brand New"]);
    }
}

#[test]
fn the_largest_plausible_library_finds_artists_and_playlists_without_errors() {
    // 50,000 songs by 2,500 artists, 301 playlists: every query a prefix of a real name finds
    // it, in a loose time (the correctness check, not a speed budget).
    let _g = serial();
    let data = big_library(17);
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &data.source);
    let names: Vec<String> = {
        let mut v: Vec<String> = data.source.albums.iter().map(|a| a.artist.clone()).collect();
        v.sort();
        v.dedup();
        v
    };
    let t = Instant::now();
    let mut found = 0usize;
    for name in names.iter().step_by(7) {
        let folded = fold(name);
        let Some(first) = folded.split(' ').find(|w| !w.is_empty()) else { continue };
        let prefix: String = first.chars().take(3).collect();
        let hits = lib.search_artists(&prefix, 25_000).unwrap();
        assert!(hits.iter().any(|a| fold(&a.name) == folded), "{prefix:?} should find {name:?}");
        found += 1;
    }
    for p in data.source.playlists.iter().step_by(5) {
        let hits = lib.search_playlists(&p.name, 25).unwrap();
        assert!(hits.iter().any(|h| h.library_id == p.library_id), "{:?}", p.name);
    }
    assert!(found > 100, "{found}");
    // An accented name, a miss, the commonest letters, and a long query all answer.
    assert!(!lib.search_artists("bjork", 25).unwrap().is_empty());
    assert!(lib.search_artists("zzzzqqq", 25).unwrap().is_empty());
    assert_eq!(lib.search_artists("e", 25).unwrap().len(), 25);
    let many: String = (0..40).map(|i| format!("w{i} ")).collect();
    assert!(lib.search_artists(&many, 25).unwrap().is_empty(), "more terms than search takes");
    let took = t.elapsed();
    eprintln!("{found} artist queries and {} playlist queries over 50,000 songs: {took:?}", data.source.playlists.len().div_ceil(5));
    assert!(took < Duration::from_secs(20), "took {took:?}");
}
