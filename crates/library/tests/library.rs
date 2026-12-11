//! am-library behaviour and speed. The budget test syncs a 50,000-song library and asserts the
//! wall-clock budgets the TUI relies on; the rest pin down ranking, folding, sync semantics and
//! that every field survives the round trip.

mod common;

use std::time::{Duration, Instant};

use am_library::{Library, SongSort, SyncProgress};
use common::*;

fn sync(lib: &mut Library, source: &FakeSource) -> am_library::SyncStats {
    lib.sync(source, &mut |_| {}).expect("sync")
}

fn mem_with(songs: Vec<am_library::Song>) -> Library {
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &FakeSource { songs, ..FakeSource::default() });
    lib
}

// ---------------------------------------------------------------------------------------------
// Search

#[test]
fn ranking_puts_name_above_artist_above_album_then_shorter_names() {
    let _g = serial();
    let lib = mem_with(vec![
        song("1", "Something Else", "Nobody", "Halo Hits"),
        song("2", "Angel", "Halo Band", "Wings"),
        song("3", "Halo (Live at Wembley Stadium)", "Beyonce", "Live"),
        song("4", "Halo", "Beyonce", "I Am... Sasha Fierce"),
        song("5", "Halogen", "Zed", "Elements"),
        song("6", "Unrelated", "Other", "Other"),
    ]);
    let hits = lib.search("halo", 50).unwrap();
    assert_eq!(
        names(&hits),
        ["Halo", "Halogen", "Halo (Live at Wembley Stadium)", "Angel", "Something Else"]
    );
    // Same ordering with a page smaller than the first tier, and across tiers.
    assert_eq!(names(&lib.search("halo", 2).unwrap()), ["Halo", "Halogen"]);
    assert_eq!(
        names(&lib.search("halo", 4).unwrap()),
        ["Halo", "Halogen", "Halo (Live at Wembley Stadium)", "Angel"]
    );
}

#[test]
fn multi_term_ranking_sums_each_terms_best_column() {
    let _g = serial();
    let lib = mem_with(vec![
        song("1", "Crazy in Love", "Beyonce", "Halo Collection"), // halo album (2) + beyonce artist (1) = 3
        song("2", "Halo", "Beyonce", "Sasha"),                    // 0 + 1 = 1
        song("3", "Beyonce Halo Tribute", "Cover Band", "Covers"), // 0 + 0 = 0
        song("4", "Run", "Halo & Beyonce", "Live"),               // 1 + 1 = 2
        song("5", "Halo Song", "Someone", "Beyonce Covers"),      // 0 + 2 = 2, longer name than "Run"
        song("6", "Halo", "Someone Else", "Nothing"),             // no beyonce: excluded
    ]);
    let hits = lib.search("beyonce halo", 50).unwrap();
    assert_eq!(
        names(&hits),
        ["Beyonce Halo Tribute", "Halo", "Run", "Halo Song", "Crazy in Love"]
    );
    // Term order does not matter.
    assert_eq!(names(&lib.search("halo beyonce", 50).unwrap()), names(&hits));
}

#[test]
fn search_ignores_case_and_diacritics_both_ways() {
    let _g = serial();
    let lib = mem_with(vec![
        song("1", "Halo", "Beyonc\u{e9}", "Album"),
        song("2", "Ace of Spades", "Mot\u{f6}rhead", "Ace of Spades"),
        song("3", "Hopp\u{ed}polla", "Sigur R\u{f3}s", "Takk..."),
        song("4", "Army of Me", "Bj\u{f6}rk", "Post"),
        song("5", "Cafe Del Mar", "Energy 52", "Cafe"),
        song("6", "Strasse", "Rammstein", "Rosenrot"),
        song("7", "Stra\u{df}e", "Someone", "Mixed"),
    ]);
    assert_eq!(names(&lib.search("beyonce", 10).unwrap()), ["Halo"]);
    assert_eq!(names(&lib.search("BEYONC\u{c9}", 10).unwrap()), ["Halo"]);
    assert_eq!(names(&lib.search("Beyonce\u{301}", 10).unwrap()), ["Halo"]);
    assert_eq!(names(&lib.search("motorhead", 10).unwrap()), ["Ace of Spades"]);
    assert_eq!(names(&lib.search("hoppipolla ros", 10).unwrap()), ["Hopp\u{ed}polla"]);
    assert_eq!(names(&lib.search("bjork", 10).unwrap()), ["Army of Me"]);
    assert_eq!(names(&lib.search("caf\u{e9}", 10).unwrap()), ["Cafe Del Mar"]);
    let strasse = lib.search("strasse", 10).unwrap();
    assert_eq!(strasse.len(), 2, "{:?}", names(&strasse));
}

#[test]
fn every_term_must_match_as_a_prefix() {
    let _g = serial();
    let lib = mem_with(vec![
        song("1", "Love Story", "Taylor Swift", "Fearless"),
        song("2", "Love Me Do", "The Beatles", "Please Please Me"),
        song("3", "Lovely", "Billie Eilish", "Lovely"),
        song("4", "Story of My Life", "One Direction", "Midnight Memories"),
        song("5", "Glove Box", "Nobody", "Nothing"),
    ]);
    assert_eq!(names(&lib.search("love story", 10).unwrap()), ["Love Story"]);
    assert_eq!(names(&lib.search("lov sto", 10).unwrap()), ["Love Story"]);
    assert_eq!(names(&lib.search("love beatles", 10).unwrap()), ["Love Me Do"]);
    // Prefix of a word, never a substring: "ove" matches nothing, "love" misses "Glove".
    assert!(lib.search("ove", 10).unwrap().is_empty());
    // Equal lengths fall back to the name: "love me do" sorts before "love story".
    assert_eq!(names(&lib.search("love", 10).unwrap()), ["Lovely", "Love Me Do", "Love Story"]);
    assert!(lib.search("love zzz", 10).unwrap().is_empty());
    // Repeated whitespace and terms are harmless.
    assert_eq!(names(&lib.search("  love   love  story ", 10).unwrap()), ["Love Story"]);
}

#[test]
fn punctuation_is_folded_and_split_words_match_glued() {
    let _g = serial();
    let lib = mem_with(vec![
        song("1", "Thunderstruck", "AC/DC", "The Razors Edge"),
        song("2", "Losing My Religion", "R.E.M.", "Out of Time"),
        song("3", "Don't Stop Believin'", "Journey", "Escape"),
        song("4", "Empire State of Mind", "Jay-Z", "The Blueprint 3"),
    ]);
    assert_eq!(names(&lib.search("acdc", 10).unwrap()), ["Thunderstruck"]);
    assert_eq!(names(&lib.search("ac/dc", 10).unwrap()), ["Thunderstruck"]);
    assert_eq!(names(&lib.search("AC DC", 10).unwrap()), ["Thunderstruck"]);
    assert_eq!(names(&lib.search("rem", 10).unwrap()), ["Losing My Religion"]);
    assert_eq!(names(&lib.search("dont stop", 10).unwrap()), ["Don't Stop Believin'"]);
    assert_eq!(names(&lib.search("don't", 10).unwrap()), ["Don't Stop Believin'"]);
    assert_eq!(names(&lib.search("don\u{2019}t", 10).unwrap()), ["Don't Stop Believin'"]);
    assert_eq!(names(&lib.search("jayz", 10).unwrap()), ["Empire State of Mind"]);
    // FTS5 syntax in the query is plain text, never an operator or an error.
    for q in ["\"", "love\"", "a OR b", "NOT x", "x*", "(", "name:x", "{name}:x", "^x", "-x", "x AND"] {
        lib.search(q, 10).unwrap_or_else(|e| panic!("query {q:?} failed: {e}"));
    }
}

#[test]
fn the_word_after_an_apostrophe_is_searchable() {
    let _g = serial();
    let lib = mem_with(vec![
        song("1", "Nothing Compares 2 U", "Sin\u{e9}ad O'Connor", "I Do Not Want"),
        song("2", "Untitled", "D\u{2019}Angelo", "Voodoo"),
        song("3", "Rock'n'Roll Train", "AC/DC", "Black Ice"),
        song("4", "It's My Life", "Bon Jovi", "Crush"),
        song("5", "We're Not Gonna Take It", "Twisted Sister", "Stay Hungry"),
    ]);
    assert_eq!(names(&lib.search("connor", 10).unwrap()), ["Nothing Compares 2 U"]);
    assert_eq!(names(&lib.search("sinead connor", 10).unwrap()), ["Nothing Compares 2 U"]);
    assert_eq!(names(&lib.search("o'connor", 10).unwrap()), ["Nothing Compares 2 U"]);
    assert_eq!(names(&lib.search("oconnor", 10).unwrap()), ["Nothing Compares 2 U"]);
    assert_eq!(names(&lib.search("angelo", 10).unwrap()), ["Untitled"]);
    assert_eq!(names(&lib.search("d'angelo", 10).unwrap()), ["Untitled"]);
    assert_eq!(names(&lib.search("roll", 10).unwrap()), ["Rock'n'Roll Train"]);
    assert_eq!(names(&lib.search("rock roll", 10).unwrap()), ["Rock'n'Roll Train"]);
    assert_eq!(names(&lib.search("rocknroll", 10).unwrap()), ["Rock'n'Roll Train"]);
    // Contraction endings are not words of their own.
    assert!(lib.search("re", 10).unwrap().is_empty());
    assert_eq!(names(&lib.search("its", 10).unwrap()), ["It's My Life"]);
}

#[test]
fn every_term_counts_even_in_long_queries() {
    let _g = serial();
    let words = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
        "sierra", "tango", "uniform", "victor", "whiskey", "xray", "yankee", "zulu", "one",
        "two", "three", "four", "five", "six", "seven",
    ];
    let long_name = words.join(" ");
    let lib = mem_with(vec![song("1", &long_name, "Band", "Album"), song("2", "Other", "B", "C")]);
    // Thirteen terms, the last matching nothing: no result may skip it.
    assert!(lib.search("a b c d e f g h i j k l zzzz", 10).unwrap().is_empty());
    assert_eq!(names(&lib.search("a b c d e f g h i j k l m", 10).unwrap()), [long_name.as_str()]);
    // Thirty-two distinct terms still search; more return nothing rather than ignore some.
    let q32 = words[..32].join(" ");
    assert_eq!(names(&lib.search(&q32, 10).unwrap()), [long_name.as_str()]);
    let mut q33 = q32.clone();
    q33.push_str(" seven");
    assert!(lib.search(&q33, 10).unwrap().is_empty());
    // Repeats do not count as distinct terms.
    let mut repeated = q32.clone();
    repeated.push_str(" alpha bravo");
    assert_eq!(names(&lib.search(&repeated, 10).unwrap()), [long_name.as_str()]);
}

#[test]
fn empty_queries_and_zero_limits_return_nothing() {
    let _g = serial();
    let lib = mem_with(vec![song("1", "Anything", "Anyone", "Anywhere")]);
    assert!(lib.search("", 10).unwrap().is_empty());
    assert!(lib.search("   \t ", 10).unwrap().is_empty());
    assert!(lib.search("!!! ... --", 10).unwrap().is_empty());
    assert!(lib.search("any", 0).unwrap().is_empty());
    assert_eq!(lib.search("any", 1).unwrap().len(), 1);
    assert!(lib.songs(SongSort::Name, 0, 0).unwrap().is_empty());
    assert!(lib.songs(SongSort::Name, 5, 10).unwrap().is_empty());
}

#[test]
fn empty_library_answers_everything() {
    let _g = serial();
    let lib = Library::open_in_memory().unwrap();
    assert!(lib.search("love", 10).unwrap().is_empty());
    assert!(lib.search("love you", 10).unwrap().is_empty());
    assert!(lib.songs(SongSort::Artist, 0, 10).unwrap().is_empty());
    assert_eq!(lib.song_count().unwrap(), 0);
    assert!(lib.albums(0, 10).unwrap().is_empty());
    assert!(lib.album_songs(&album("x", "X", "Y", None)).unwrap().is_empty());
    assert!(lib.playlists().unwrap().is_empty());
    assert!(lib.playlist_songs("p.none").unwrap().is_empty());
    assert_eq!(lib.last_synced().unwrap(), None);
}

// ---------------------------------------------------------------------------------------------
// Round trip, browse and playlists

fn full_song() -> am_library::Song {
    am_library::Song {
        catalog_id: Some("1440857781".into()),
        library_id: Some("i.ABCDEFGH".into()),
        name: "Hopp\u{ed}polla \u{2013} \u{6771}\u{4eac} \u{1F3B5}".into(),
        artist: "Sigur R\u{f3}s".into(),
        album: "Takk...".into(),
        album_artist: Some("Sigur R\u{f3}s & Friends".into()),
        duration_ms: u32::MAX,
        track_number: Some(4),
        disc_number: Some(2),
        year: Some(2005),
        genre: Some("Post-Rock".into()),
        artwork: Some("https://example.com/{w}x{h}bb.jpg".into()),
        explicit: true,
        date_added: Some("2024-01-02T03:04:05Z".into()),
    }
}

#[test]
fn every_song_field_round_trips() {
    let _g = serial();
    let full = full_song();
    let bare = am_library::Song {
        name: "Bare".into(),
        artist: String::new(),
        album: String::new(),
        ..am_library::Song::default()
    };
    let mut pl = playlist("1", "Mixed");
    pl.catalog_id = Some("pl.123".into());
    pl.description = Some("desc".into());
    pl.curator = Some("curator".into());
    pl.artwork = Some("art".into());
    pl.track_count = Some(2);
    pl.last_modified = Some("2025-05-05T05:05:05Z".into());
    let mut al = album("1", "Takk...", "Sigur R\u{f3}s & Friends", Some(2005));
    al.track_count = Some(11);
    al.artwork = Some("art".into());
    al.date_added = Some("2024-01-02T03:04:05Z".into());
    let source = FakeSource {
        songs: vec![full.clone(), bare.clone()],
        albums: vec![al.clone()],
        playlists: vec![pl.clone()],
        tracks: vec![vec![bare.clone(), full.clone()]],
        fail_on_playlist: None,
    };
    let mut lib = Library::open_in_memory().unwrap();
    let stats = sync(&mut lib, &source);
    assert_eq!((stats.songs, stats.albums, stats.playlists), (2, 1, 1));

    let mut all = lib.songs(SongSort::Name, 0, 10).unwrap();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    let mut expected = vec![full.clone(), bare.clone()];
    expected.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(all, expected);
    assert_eq!(lib.search("hoppipolla", 10).unwrap(), vec![full.clone()]);
    assert_eq!(lib.search("\u{6771}\u{4eac}", 10).unwrap(), vec![full.clone()]);
    assert_eq!(lib.album_songs(&al).unwrap(), vec![full.clone()]);
    assert_eq!(lib.playlist_songs("p.1").unwrap(), vec![bare, full]);
    assert_eq!(lib.playlists().unwrap(), vec![pl]);
    assert_eq!(lib.albums(0, 10).unwrap(), vec![al]);
}

#[test]
fn browse_orders_and_paging() {
    let _g = serial();
    let mut a = song("a", "\u{c9}clair", "Zed", "Alpha");
    a.date_added = Some("2020-01-01T00:00:00Z".into());
    a.track_number = Some(2);
    let mut b = song("b", "apple", "Abba", "Gold");
    b.date_added = Some("2023-06-01T00:00:00Z".into());
    let mut c = song("c", "Banana", "abba", "Arrival");
    c.date_added = None;
    let mut d = song("d", "cherry", "Zed", "Alpha");
    d.date_added = Some("2021-01-01T00:00:00Z".into());
    d.track_number = Some(1);
    let lib = mem_with(vec![a, b, c, d]);

    assert_eq!(names(&lib.songs(SongSort::Name, 0, 10).unwrap()), ["apple", "Banana", "cherry", "\u{c9}clair"]);
    assert_eq!(names(&lib.songs(SongSort::Artist, 0, 10).unwrap()), ["Banana", "apple", "cherry", "\u{c9}clair"]);
    assert_eq!(names(&lib.songs(SongSort::Album, 0, 10).unwrap()), ["cherry", "\u{c9}clair", "Banana", "apple"]);
    assert_eq!(names(&lib.songs(SongSort::DateAdded, 0, 10).unwrap()), ["apple", "cherry", "\u{c9}clair", "Banana"]);
    assert_eq!(names(&lib.songs(SongSort::Name, 1, 2).unwrap()), ["Banana", "cherry"]);
    assert_eq!(names(&lib.songs(SongSort::Name, 3, 100).unwrap()), ["\u{c9}clair"]);
    assert_eq!(lib.song_count().unwrap(), 4);
}

#[test]
fn albums_sort_by_artist_year_name_and_list_their_songs_in_disc_track_order() {
    let _g = serial();
    let albums = vec![
        album("1", "Zebra", "Beach House", Some(2010)),
        album("2", "Teen Dream", "Beach House", Some(2010)),
        album("3", "Devotion", "Beach House", Some(2008)),
        album("4", "Undated", "Beach House", None),
        album("5", "Abbey Road", "The Beatles", Some(1969)),
        album("6", "Greatest Hits", "Queen", Some(1981)),
        album("7", "Greatest Hits", "ABBA", Some(1975)),
    ];
    let mut songs = Vec::new();
    for (i, (disc, track)) in [(2, 1), (1, 2), (1, 1), (2, 2)].into_iter().enumerate() {
        let mut s = song(&format!("tz{i}"), &format!("Zebra d{disc}t{track}"), "Beach House", "Zebra");
        s.disc_number = Some(disc);
        s.track_number = Some(track);
        songs.push(s);
    }
    // Linked by album artist although the track artist differs.
    let mut feat = song("ar", "Come Together", "The Beatles feat. Nobody", "Abbey Road");
    feat.album_artist = Some("The Beatles".into());
    feat.track_number = Some(1);
    songs.push(feat);
    // Same album title, two artists: kept apart.
    songs.push(song("q1", "Bohemian Rhapsody", "Queen", "Greatest Hits"));
    songs.push(song("a1", "Waterloo", "ABBA", "Greatest Hits"));
    let lib = {
        let mut lib = Library::open_in_memory().unwrap();
        sync(&mut lib, &FakeSource { songs, albums: albums.clone(), ..FakeSource::default() });
        lib
    };

    let listed: Vec<String> = lib.albums(0, 100).unwrap().into_iter().map(|a| a.name).collect();
    assert_eq!(
        listed,
        ["Greatest Hits", "Devotion", "Teen Dream", "Zebra", "Undated", "Greatest Hits", "Abbey Road"]
    );
    assert_eq!(lib.albums(0, 100).unwrap()[0].artist, "ABBA");
    let page: Vec<String> = lib.albums(2, 2).unwrap().into_iter().map(|a| a.name).collect();
    assert_eq!(page, ["Teen Dream", "Zebra"]);

    assert_eq!(
        names(&lib.album_songs(&albums[0]).unwrap()),
        ["Zebra d1t1", "Zebra d1t2", "Zebra d2t1", "Zebra d2t2"]
    );
    assert_eq!(names(&lib.album_songs(&albums[4]).unwrap()), ["Come Together"]);
    assert_eq!(names(&lib.album_songs(&albums[5]).unwrap()), ["Bohemian Rhapsody"]);
    assert_eq!(names(&lib.album_songs(&albums[6]).unwrap()), ["Waterloo"]);
    // Albums the library does not hold by id. Same title and artist as a library album: that
    // album's songs (with or without ids, and whatever the punctuation and case).
    let mut catalog = album("x", "ZEBRA!", "beach house", None);
    catalog.library_id = None;
    assert_eq!(lib.album_songs(&catalog).unwrap().len(), 4);
    catalog.catalog_id = None;
    assert_eq!(lib.album_songs(&catalog).unwrap().len(), 4);
    // Found by catalogue id even under another name.
    let mut by_catalog_id = album("x", "Renamed", "Nobody", None);
    by_catalog_id.library_id = None;
    by_catalog_id.catalog_id = Some("ca1".into());
    assert_eq!(lib.album_songs(&by_catalog_id).unwrap().len(), 4);
    // Same title by an unrelated artist: none of the library album's songs.
    assert!(lib.album_songs(&album("x", "Zebra", "Someone Else", None)).unwrap().is_empty());
    assert!(lib.album_songs(&album("x", "Greatest Hits", "Bee Gees", None)).unwrap().is_empty());
    assert!(lib.album_songs(&album("y", "Nope", "Nobody", None)).unwrap().is_empty());
    assert!(lib.album_songs(&album("y", "", "Nobody", None)).unwrap().is_empty());
}

/// Songs without an album artist (Apple sends one only sometimes) on two library albums that
/// share a title, one of them a compilation.
#[test]
fn shared_album_titles_never_borrow_another_albums_songs() {
    let _g = serial();
    let va = album("va", "Greatest Hits", "Various Artists", Some(1992));
    let queen = album("q", "Greatest Hits", "Queen", Some(1981));
    let mut waterloo = song("w", "Waterloo", "ABBA", "Greatest Hits");
    waterloo.track_number = Some(1);
    let mut rhapsody = song("b", "Bohemian Rhapsody", "Queen", "Greatest Hits");
    rhapsody.year = Some(1981);
    rhapsody.track_number = Some(1);
    let mut pressure = song("u", "Under Pressure", "Queen & David Bowie", "Greatest Hits");
    pressure.year = Some(1981);
    pressure.track_number = Some(2);
    let mut source = FakeSource {
        songs: vec![waterloo.clone(), rhapsody.clone(), pressure.clone()],
        albums: vec![va.clone(), queen.clone()],
        ..FakeSource::default()
    };
    let mut lib = Library::open_in_memory().unwrap();
    // Waterloo credits neither album artist, and Queen performs other library songs, so the
    // compilation takes it: with no year, with its own year, and with a year that happens to be
    // Queen's. The credit ties Under Pressure to Queen.
    for year in [None, Some(1992), Some(1981)] {
        source.songs[0].year = year;
        sync(&mut lib, &source);
        assert_eq!(names(&lib.album_songs(&va).unwrap()), ["Waterloo"], "year {year:?}");
        assert_eq!(
            names(&lib.album_songs(&queen).unwrap()),
            ["Bohemian Rhapsody", "Under Pressure"],
            "year {year:?}"
        );
    }
    // A catalogue "Greatest Hits" by Queen resolves to the library one.
    let mut catalog_queen = queen.clone();
    catalog_queen.library_id = None;
    catalog_queen.catalog_id = Some("elsewhere".into());
    assert_eq!(names(&lib.album_songs(&catalog_queen).unwrap()), ["Bohemian Rhapsody", "Under Pressure"]);

    // Two performers' albums share the title and a third artist's track credits neither: it is
    // listed under neither, even with a matching year, and neither lists the other's songs.
    let abba = album("abba", "Greatest Hits", "ABBA", Some(1981));
    let mut mystery = song("m", "Mystery", "Someone", "Greatest Hits");
    mystery.year = Some(1981);
    let source = FakeSource {
        songs: vec![waterloo.clone(), rhapsody.clone(), mystery],
        albums: vec![abba.clone(), queen.clone()],
        ..FakeSource::default()
    };
    sync(&mut lib, &source);
    assert_eq!(names(&lib.album_songs(&abba).unwrap()), ["Waterloo"]);
    assert_eq!(names(&lib.album_songs(&queen).unwrap()), ["Bohemian Rhapsody"]);
    // A catalogue album by that artist finds the unclaimed song by title and artist, and one
    // credited to "Someone & Friends" through the shared artist words.
    let someone = album("s1", "Greatest Hits", "Someone", None);
    assert_eq!(names(&lib.album_songs(&someone).unwrap()), ["Mystery"]);
    let friends = album("s2", "Greatest Hits", "Someone & Friends", None);
    assert_eq!(names(&lib.album_songs(&friends).unwrap()), ["Mystery"]);
    // The same artwork is strong enough evidence on its own.
    let mut source = source;
    source.songs[2].artwork = Some("https://example.com/queen-gh.jpg".into());
    source.albums[1].artwork = Some("https://example.com/queen-gh.jpg".into());
    sync(&mut lib, &source);
    assert_eq!(names(&lib.album_songs(&queen).unwrap()), ["Bohemian Rhapsody", "Mystery"]);
}

/// Two self-titled albums by one artist: the song year keeps them apart.
#[test]
fn same_title_and_artist_albums_are_told_apart_by_year() {
    let _g = serial();
    let blue = album("1994", "Weezer", "Weezer", Some(1994));
    let green = album("2001", "Weezer", "Weezer", Some(2001));
    let mut songs = Vec::new();
    for (year, tag) in [(1994, "W1994"), (2001, "W2001")] {
        for t in 1..=2 {
            let mut s = song(&format!("{tag}{t}"), &format!("{tag} t{t}"), "Weezer", "Weezer");
            s.year = Some(year);
            s.track_number = Some(t);
            s.album_artist = Some("Weezer".into());
            songs.push(s);
        }
    }
    let lib = {
        let mut lib = Library::open_in_memory().unwrap();
        sync(&mut lib, &FakeSource { songs, albums: vec![blue.clone(), green.clone()], ..FakeSource::default() });
        lib
    };
    assert_eq!(names(&lib.album_songs(&blue).unwrap()), ["W1994 t1", "W1994 t2"]);
    assert_eq!(names(&lib.album_songs(&green).unwrap()), ["W2001 t1", "W2001 t2"]);
    // A catalogue copy picks the library album of its year.
    let mut catalog_green = green.clone();
    catalog_green.library_id = None;
    catalog_green.catalog_id = None;
    assert_eq!(names(&lib.album_songs(&catalog_green).unwrap()), ["W2001 t1", "W2001 t2"]);
}

#[test]
fn playlists_keep_order_and_duplicates() {
    let _g = serial();
    let s: Vec<_> = (0..4).map(|i| song(&i.to_string(), &format!("Song {i}"), "A", "B")).collect();
    let mut shared = playlist("2", "Shared");
    shared.library_id = None;
    shared.catalog_id = Some("pl.shared".into());
    let source = FakeSource {
        songs: s.clone(),
        playlists: vec![playlist("1", "Repeats"), shared, playlist("3", "Empty")],
        tracks: vec![
            vec![s[2].clone(), s[0].clone(), s[2].clone(), s[3].clone(), s[2].clone()],
            vec![s[1].clone()],
            vec![],
        ],
        ..FakeSource::default()
    };
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &source);
    assert_eq!(
        names(&lib.playlist_songs("p.1").unwrap()),
        ["Song 2", "Song 0", "Song 2", "Song 3", "Song 2"]
    );
    assert_eq!(names(&lib.playlist_songs("pl.shared").unwrap()), ["Song 1"]);
    assert!(lib.playlist_songs("p.3").unwrap().is_empty());
    assert!(lib.playlist_songs("p.unknown").unwrap().is_empty());
    let listed: Vec<String> = lib.playlists().unwrap().into_iter().map(|p| p.name).collect();
    assert_eq!(listed, ["Repeats", "Shared", "Empty"]);
}

// ---------------------------------------------------------------------------------------------
// Sync semantics

#[test]
fn resync_replaces_stale_rows() {
    let _g = serial();
    let first = FakeSource {
        songs: vec![song("1", "Old Song", "Old Artist", "Old Album"), song("2", "Kept", "K", "K")],
        albums: vec![album("1", "Old Album", "Old Artist", None)],
        playlists: vec![playlist("1", "Old List")],
        tracks: vec![vec![song("1", "Old Song", "Old Artist", "Old Album")]],
        fail_on_playlist: None,
    };
    let second = FakeSource {
        songs: vec![
            song("2", "Kept", "K", "K"),
            song("3", "New Song", "New Artist", "New Album"),
            song("4", "Newer Song", "New Artist", "New Album"),
        ],
        albums: vec![album("2", "New Album", "New Artist", None)],
        playlists: vec![playlist("2", "New List")],
        tracks: vec![vec![song("3", "New Song", "New Artist", "New Album")]],
        fail_on_playlist: None,
    };
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &first);
    assert_eq!(names(&lib.search("old", 10).unwrap()), ["Old Song"]);
    let stats = sync(&mut lib, &second);
    assert_eq!((stats.songs, stats.albums, stats.playlists), (3, 1, 1));
    assert!(lib.search("old", 10).unwrap().is_empty());
    assert_eq!(names(&lib.search("new", 10).unwrap()), ["New Song", "Newer Song"]);
    assert_eq!(lib.song_count().unwrap(), 3);
    assert_eq!(names(&lib.songs(SongSort::Name, 0, 10).unwrap()), ["Kept", "New Song", "Newer Song"]);
    assert_eq!(lib.albums(0, 10).unwrap().len(), 1);
    assert!(lib.album_songs(&album("1", "Old Album", "Old Artist", None)).unwrap().is_empty());
    assert!(lib.playlist_songs("p.1").unwrap().is_empty());
    assert_eq!(names(&lib.playlist_songs("p.2").unwrap()), ["New Song"]);
    // Syncing to nothing empties everything.
    sync(&mut lib, &FakeSource::default());
    assert_eq!(lib.song_count().unwrap(), 0);
    assert!(lib.search("kept", 10).unwrap().is_empty());
    assert!(lib.playlists().unwrap().is_empty());
}

#[test]
fn failed_sync_changes_nothing() {
    let _g = serial();
    let good = FakeSource {
        songs: vec![song("1", "Survivor", "A", "B")],
        playlists: vec![playlist("1", "List")],
        tracks: vec![vec![song("1", "Survivor", "A", "B")]],
        ..FakeSource::default()
    };
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &good);
    let when = lib.last_synced().unwrap();
    let bad = FakeSource {
        songs: vec![song("2", "Intruder", "A", "B")],
        playlists: vec![playlist("1", "List"), playlist("2", "Broken")],
        tracks: vec![vec![], vec![]],
        fail_on_playlist: Some(1),
        ..FakeSource::default()
    };
    let err = lib.sync(&bad, &mut |_| {}).unwrap_err();
    assert!(format!("{err:#}").contains("simulated network failure"), "{err:#}");
    assert_eq!(names(&lib.search("survivor", 10).unwrap()), ["Survivor"]);
    assert!(lib.search("intruder", 10).unwrap().is_empty());
    assert_eq!(names(&lib.playlist_songs("p.1").unwrap()), ["Survivor"]);
    assert_eq!(lib.last_synced().unwrap(), when);
}

#[test]
fn readers_see_the_previous_library_until_the_commit() {
    let _g = serial();
    let db = TempDb::new("readers");
    let mut writer = Library::open(db.path()).unwrap();
    sync(&mut writer, &FakeSource { songs: vec![song("1", "Before", "A", "B")], ..FakeSource::default() });
    let reader = Library::open(db.path()).unwrap();
    assert_eq!(names(&reader.search("before", 10).unwrap()), ["Before"]);

    let next = FakeSource {
        songs: (0..20_000).map(|i| song(&i.to_string(), &format!("After {i}"), "A", "B")).collect(),
        ..FakeSource::default()
    };
    let mut checked_while_saving = 0;
    let mut opened_while_saving = false;
    writer
        .sync(&next, &mut |p: SyncProgress| {
            if p.stage == "saving" {
                // The write transaction is open: the reader still sees exactly the old library.
                assert_eq!(names(&reader.search("before", 10).unwrap()), ["Before"]);
                assert!(reader.search("after", 10).unwrap().is_empty());
                assert_eq!(reader.song_count().unwrap(), 1);
                checked_while_saving += 1;
                if p.done > 0 && !opened_while_saving {
                    // Opening a new connection mid-write must not wait for the writer.
                    let t = Instant::now();
                    let late = Library::open(db.path()).unwrap();
                    assert_eq!(names(&late.search("before", 10).unwrap()), ["Before"]);
                    assert!(t.elapsed() < Duration::from_secs(1), "open waited {:?}", t.elapsed());
                    opened_while_saving = true;
                }
            }
        })
        .unwrap();
    assert!(checked_while_saving >= 2, "saving reported {checked_while_saving} times");
    assert!(opened_while_saving);
    assert!(reader.search("before", 10).unwrap().is_empty());
    assert_eq!(reader.search("after", 10).unwrap().len(), 10);
    assert_eq!(reader.song_count().unwrap(), 20_000);
}

#[test]
fn progress_reports_every_stage_in_order() {
    let _g = serial();
    let source = FakeSource {
        songs: (0..250).map(|i| song(&i.to_string(), "S", "A", "B")).collect(),
        playlists: vec![playlist("1", "L"), playlist("2", "M")],
        tracks: vec![vec![], vec![]],
        ..FakeSource::default()
    };
    let mut seen: Vec<SyncProgress> = Vec::new();
    let mut lib = Library::open_in_memory().unwrap();
    lib.sync(&source, &mut |p| seen.push(p)).unwrap();
    let mut stages: Vec<&str> = seen.iter().map(|p| p.stage).collect();
    stages.dedup();
    assert_eq!(stages, ["songs", "albums", "playlists", "playlist tracks", "saving", "done"]);
    assert!(seen.iter().any(|p| p.stage == "songs" && p.done == 100 && p.total == Some(250)));
    let saving_done = seen.iter().filter(|p| p.stage == "saving").last().unwrap();
    assert_eq!(saving_done.done, saving_done.total.unwrap());
}

#[test]
fn last_synced_is_iso8601_utc() {
    let _g = serial();
    let mut lib = Library::open_in_memory().unwrap();
    assert_eq!(lib.last_synced().unwrap(), None);
    sync(&mut lib, &FakeSource::default());
    let when = lib.last_synced().unwrap().expect("set after a sync");
    let b = when.as_bytes();
    assert_eq!(b.len(), 20, "{when}");
    assert!(
        b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' && b[19] == b'Z',
        "{when}"
    );
    assert!(when.as_str() >= "2026-01-01T00:00:00Z", "{when}");
}

#[test]
fn schema_version_change_rebuilds_and_reopen_keeps_data() {
    let _g = serial();
    let db = TempDb::new("schema");
    {
        let mut lib = Library::open(db.path()).unwrap();
        sync(&mut lib, &FakeSource { songs: vec![song("1", "Persisted", "A", "B")], ..FakeSource::default() });
    }
    {
        let lib = Library::open(db.path()).unwrap();
        assert_eq!(names(&lib.search("persisted", 10).unwrap()), ["Persisted"]);
        assert!(lib.last_synced().unwrap().is_some());
    }
    {
        let conn = rusqlite::Connection::open(db.path()).unwrap();
        conn.execute_batch("PRAGMA user_version = 999; CREATE TABLE leftover(x);").unwrap();
    }
    let lib = Library::open(db.path()).unwrap();
    assert_eq!(lib.song_count().unwrap(), 0);
    assert_eq!(lib.last_synced().unwrap(), None);
    assert!(lib.search("persisted", 10).unwrap().is_empty());
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    let leftover: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_schema WHERE name = 'leftover'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(leftover, 0);
}

#[test]
fn a_damaged_library_file_is_set_aside_and_replaced() {
    let _g = serial();
    let db = TempDb::new("damaged");
    let dir = db.path().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let bad = dir.join("library.db.bad");
    let one = FakeSource { songs: vec![song("1", "Refilled", "A", "B")], ..FakeSource::default() };

    // A stray file that is not a database at all.
    std::fs::write(db.path(), b"not a database, just some text. ".repeat(512)).unwrap();
    {
        let mut lib = Library::open(db.path()).expect("opens a fresh library");
        assert_eq!(lib.song_count().unwrap(), 0);
        sync(&mut lib, &one);
        assert_eq!(names(&lib.search("refilled", 10).unwrap()), ["Refilled"]);
    }
    assert!(bad.exists(), "the damaged file is kept aside");

    // A real library whose first page was overwritten: SQLite reports it as malformed.
    {
        let mut bytes = std::fs::read(db.path()).unwrap();
        assert!(bytes.len() > 4096);
        bytes[100..4096].fill(0xEE);
        std::fs::write(db.path(), &bytes).unwrap();
    }
    {
        let mut lib = Library::open(db.path()).expect("opens a fresh library");
        assert_eq!(lib.song_count().unwrap(), 0);
        assert!(lib.search("refilled", 10).unwrap().is_empty());
        sync(&mut lib, &one);
        assert_eq!(lib.song_count().unwrap(), 1);
    }
    // And a healthy library reopens untouched.
    let lib = Library::open(db.path()).unwrap();
    assert_eq!(names(&lib.search("refilled", 10).unwrap()), ["Refilled"]);
}

fn wal_len(db: &std::path::Path) -> u64 {
    std::fs::metadata(db.with_extension("db-wal")).map(|m| m.len()).unwrap_or(0)
}

/// A reader busy on its own connection (the UI) must not leave the sync's whole WAL behind.
#[test]
fn sync_truncates_the_wal_while_another_connection_keeps_reading() {
    let _g = serial();
    let db = TempDb::new("busy-reader");
    let mut writer = Library::open(db.path()).unwrap();
    sync(&mut writer, &FakeSource { songs: vec![song("1", "Before", "A", "B")], ..FakeSource::default() });
    let next = FakeSource {
        songs: (0..20_000).map(|i| song(&i.to_string(), &format!("After {i} Love Song"), "A", "B")).collect(),
        ..FakeSource::default()
    };
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = {
        let (path, stop) = (db.path().to_path_buf(), stop.clone());
        std::thread::spawn(move || {
            let lib = Library::open(&path).unwrap();
            let mut reads = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                lib.search("l s", 500).unwrap();
                lib.songs(SongSort::Name, 0, 200).unwrap();
                reads += 1;
            }
            reads
        })
    };
    std::thread::sleep(Duration::from_millis(20));
    let t = Instant::now();
    sync(&mut writer, &next);
    let took = t.elapsed();
    let wal = wal_len(db.path());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let reads = reader.join().unwrap();
    eprintln!("sync with a busy reader: {:.0} ms, WAL {wal} bytes after, {reads} reader rounds", ms(took));
    assert!(reads > 0);
    assert!(wal < 1 << 20, "WAL is {wal} bytes after a sync with a busy reader");
}

const RECOVERY_OPEN_BUDGET: Duration = Duration::from_millis(60);

/// The rare worst case for open(): the process died after a full-library sync committed but
/// before its WAL was checkpointed (here a reader held its snapshot across the whole sync), so
/// the next open replays the whole WAL. Not the 30 ms clean-open budget: this is recovery.
#[test]
fn open_after_an_unclean_exit_replays_a_full_wal_within_budget() {
    let _g = serial();
    let lib_data = big_library(3);
    let db = TempDb::new("unclean");
    let crashed = TempDb::new("unclean-copy");
    let mut writer = Library::open(db.path()).unwrap();
    let pinned = rusqlite::Connection::open(db.path()).unwrap();
    pinned.execute_batch("BEGIN; SELECT count(*) FROM songs;").unwrap();
    writer.sync(&lib_data.source, &mut |_| {}).unwrap();
    let wal = wal_len(db.path());
    assert!(wal > 8 << 20, "expected a full WAL, found {wal} bytes");

    // Copy the files as a crash would leave them (both connections still open).
    std::fs::create_dir_all(crashed.path().parent().unwrap()).unwrap();
    std::fs::write(crashed.path(), std::fs::read(db.path()).unwrap()).unwrap();
    std::fs::write(
        crashed.path().with_extension("db-wal"),
        std::fs::read(db.path().with_extension("db-wal")).unwrap(),
    )
    .unwrap();
    pinned.execute_batch("COMMIT").unwrap();
    drop((pinned, writer));

    let t = Instant::now();
    let lib = Library::open(crashed.path()).unwrap();
    let took = t.elapsed();
    eprintln!("open replaying a {:.1} MB WAL: {:.2} ms", wal as f64 / 1048576.0, ms(took));
    assert_eq!(lib.song_count().unwrap(), 50_000);
    assert_eq!(lib.playlist_songs(&lib_data.big_playlist).unwrap().len(), 5_000);
    assert!(took < RECOVERY_OPEN_BUDGET, "open with a full WAL took {:.2} ms", ms(took));
}

#[test]
fn default_path_is_under_local_app_data() {
    let path = am_library::default_path();
    assert!(path.ends_with("amtui/library.db") || path.ends_with("amtui\\library.db"), "{path:?}");
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        assert!(path.starts_with(base));
    }
    assert_eq!(am_library::Library::default_path(), path);
}

// ---------------------------------------------------------------------------------------------
// The largest plausible library, against the budgets

const SYNC_BUDGET: Duration = Duration::from_millis(2500);
const OPEN_BUDGET: Duration = Duration::from_millis(30);
const SEARCH_P95_BUDGET: Duration = Duration::from_millis(5);
const PAGE_BUDGET: Duration = Duration::from_millis(5);
const PLAYLIST_BUDGET: Duration = Duration::from_millis(10);
/// Not in the spec: an album's track list should open as fast as a browse page.
const ALBUM_SONGS_BUDGET: Duration = Duration::from_millis(2);

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[test]
fn big_library_meets_every_budget() {
    let _g = serial();
    let lib_data = big_library(7);
    let source = &lib_data.source;
    let db = TempDb::new("big");

    // Sync: everything inserted in one transaction.
    let mut lib = Library::open(db.path()).unwrap();
    let t = Instant::now();
    let stats = lib.sync(source, &mut |_| {}).unwrap();
    let sync_time = t.elapsed();
    assert_eq!(stats.songs, 50_000);
    assert_eq!(stats.albums, 4_000);
    assert_eq!(stats.playlists, 301);
    // The sync left no large WAL behind for a crash to replay.
    let wal = wal_len(db.path());
    assert!(wal < 1 << 20, "WAL is {wal} bytes after sync");
    drop(lib);

    // Open an existing database.
    let t = Instant::now();
    let lib = Library::open(db.path()).unwrap();
    let open_time = t.elapsed();

    // Browse page and the big playlist, first call after open (cold statement cache).
    let t = Instant::now();
    let page = lib.songs(SongSort::Name, 0, 200).unwrap();
    let page_time = t.elapsed();
    let t = Instant::now();
    let big = lib.playlist_songs(&lib_data.big_playlist).unwrap();
    let playlist_time = t.elapsed();

    // Search: 200 varied queries, each timed, at the TUI's page size and at a smaller one.
    let qs = queries(&lib_data, 200, 11);
    let mut runs = Vec::new();
    let mut results_by_limit = Vec::new();
    for limit in SEARCH_LIMITS {
        let mut times = Vec::with_capacity(qs.len());
        let mut results = Vec::with_capacity(qs.len());
        for q in &qs {
            let t = Instant::now();
            let hits = lib.search(q, limit).unwrap();
            times.push(t.elapsed());
            results.push(hits);
        }
        runs.push(Percentiles::new(&format!("search({limit})"), &qs, &times));
        results_by_limit.push(results);
    }

    // Adversarial search: every single letter, every pair of single letters and 500 triples
    // (the queries with the largest candidate sets and the thinnest name tiers).
    let letters: Vec<char> = ('a'..='z').collect();
    let mut hard: Vec<String> = letters.iter().map(|c| c.to_string()).collect();
    for &a in &letters {
        for &b in &letters {
            hard.push(format!("{a} {b}"));
        }
    }
    let mut rng = Rng::new(5);
    for _ in 0..500 {
        hard.push(format!("{} {} {}", rng.pick(&letters), rng.pick(&letters), rng.pick(&letters)));
    }
    let mut hard_runs = Vec::new();
    for limit in SEARCH_LIMITS {
        let times: Vec<Duration> = hard
            .iter()
            .map(|q| {
                let t = Instant::now();
                lib.search(q, limit).unwrap();
                t.elapsed()
            })
            .collect();
        hard_runs.push(Percentiles::new(&format!("adversarial({limit})"), &hard, &times));
    }

    // The longest query accepted: 32 distinct terms, prefixes of one song's own words.
    let prefix_terms = |s: &am_library::Song| {
        let mut terms: Vec<String> = Vec::new();
        for field in [&s.name, &s.artist, &s.album] {
            for word in am_library::fold(field).split(' ').filter(|w| !w.is_empty()) {
                for end in 1..=word.chars().count() {
                    let t: String = word.chars().take(end).collect();
                    if !terms.contains(&t) && terms.len() < 32 {
                        terms.push(t);
                    }
                }
            }
        }
        terms
    };
    let target = source.songs.iter().find(|s| prefix_terms(s).len() == 32).expect("a long song");
    let long_terms = prefix_terms(target);
    let long_query = long_terms.join(" ");
    let mut long_times: Vec<Duration> = (0..9)
        .map(|_| {
            let t = Instant::now();
            lib.search(&long_query, 500).unwrap();
            t.elapsed()
        })
        .collect();
    long_times.sort();
    let long_time = long_times[long_times.len() / 2];
    let long_hits = lib.search(&long_query, 500).unwrap();

    // Other pages, warm.
    let t = Instant::now();
    let deep = lib.songs(SongSort::DateAdded, 49_800, 200).unwrap();
    let deep_time = t.elapsed();
    let t = Instant::now();
    let albums = lib.albums(3_900, 200).unwrap();
    let albums_time = t.elapsed();
    let all_albums = lib.albums(0, 10_000).unwrap();
    let sample: Vec<&am_library::Album> = all_albums.iter().step_by(40).collect();
    let t = Instant::now();
    let by_id: Vec<Vec<am_library::Song>> = sample.iter().map(|a| lib.album_songs(a).unwrap()).collect();
    let album_songs_time = t.elapsed() / sample.len() as u32;
    let album_tracks: usize = by_id.iter().map(Vec::len).sum();
    // The same albums seen from the catalogue (no ids): found by title and artist.
    let catalog: Vec<am_library::Album> = sample
        .iter()
        .map(|a| am_library::Album { library_id: None, catalog_id: None, ..(*a).clone() })
        .collect();
    let t = Instant::now();
    let by_key: Vec<Vec<am_library::Song>> = catalog.iter().map(|a| lib.album_songs(a).unwrap()).collect();
    let catalog_time = t.elapsed() / sample.len() as u32;
    // And by an artist the library does not hold: the unclaimed-song fallbacks, which find
    // nothing (no synthetic artist can share a word with this one).
    let t = Instant::now();
    for a in &catalog {
        let stranger = am_library::Album { artist: "Qqq Qqqx".into(), ..a.clone() };
        assert!(lib.album_songs(&stranger).unwrap().is_empty(), "{:?}", stranger.name);
    }
    let stranger_time = t.elapsed() / sample.len() as u32;

    eprintln!(
        "big library: sync {:.0} ms (reported {} ms), open {:.2} ms, songs(Name,0,200) {:.2} ms, \
         playlist_songs(5000) {:.2} ms, songs(DateAdded,49800,200) {:.2} ms, \
         albums(3900,200) {:.2} ms, album_songs avg {:.3} ms by id, {:.3} ms by title and \
         artist, {:.3} ms unknown artist, {}-term search median {:.3} ms (max {:.3} ms)",
        ms(sync_time),
        stats.millis,
        ms(open_time),
        ms(page_time),
        ms(playlist_time),
        ms(deep_time),
        ms(albums_time),
        ms(album_songs_time),
        ms(catalog_time),
        ms(stranger_time),
        long_terms.len(),
        ms(long_time),
        ms(*long_times.last().unwrap()),
    );
    for p in runs.iter().chain(&hard_runs) {
        eprintln!("  {p}");
    }

    assert!(sync_time < SYNC_BUDGET, "sync took {:.0} ms", ms(sync_time));
    assert!(open_time < OPEN_BUDGET, "open took {:.2} ms", ms(open_time));
    assert!(page_time < PAGE_BUDGET, "songs(Name, 0, 200) took {:.2} ms", ms(page_time));
    assert!(playlist_time < PLAYLIST_BUDGET, "playlist_songs took {:.2} ms", ms(playlist_time));
    for p in &runs {
        assert!(p.p95 < SEARCH_P95_BUDGET, "{p}");
    }
    for p in &hard_runs {
        assert!(p.p99 < SEARCH_P95_BUDGET, "{p}");
    }
    assert!(long_time < SEARCH_P95_BUDGET, "32-term search median {:.3} ms", ms(long_time));
    for (what, took) in [("by id", album_songs_time), ("by key", catalog_time), ("unknown", stranger_time)] {
        assert!(took < ALBUM_SONGS_BUDGET, "album_songs {what} took {:.3} ms", ms(took));
    }

    // And the answers are right.
    assert_eq!(lib.song_count().unwrap(), 50_000);
    assert_eq!(page.len(), 200);
    let keys: Vec<String> = page.iter().map(|s| am_library::fold(&s.name)).collect();
    assert!(keys.windows(2).all(|w| w[0] <= w[1]), "Name order broken");
    assert_eq!(deep.len(), 200);
    assert_eq!(albums.len(), 100);
    let expected_big = &source.tracks[source.tracks.len() - 1];
    assert_eq!(big.len(), 5_000);
    assert_eq!(&big, expected_big);
    assert!(album_tracks >= 1_000, "only {album_tracks} tracks on {} albums", sample.len());
    // Linking quality: synthetic song `i.N` belongs to album `l.(N * 4000 / 50000)`. Almost
    // every song is listed, each under an album with its title, and nearly all under their own
    // (a twin album with the same title, artist and year can take a few).
    let (mut linked, mut elsewhere) = (0, 0);
    for a in &all_albums {
        for s in lib.album_songs(a).unwrap() {
            assert_eq!(am_library::fold(&s.album), am_library::fold(&a.name), "{:?}", s.name);
            let n = usize::from_str_radix(&s.library_id.as_deref().unwrap()[2..], 16).unwrap();
            if a.library_id != Some(format!("l.{:08X}", n * 4_000 / 50_000)) {
                elsewhere += 1;
            }
            linked += 1;
        }
    }
    eprintln!("album links: {linked} of 50000 songs listed, {elsewhere} under a twin album");
    assert!(linked >= 49_900, "only {linked} of 50,000 songs are listed under an album");
    assert!(elsewhere <= 50, "{elsewhere} songs are listed under another album");
    // A catalogue copy lists what the library album lists, unless another library album has the
    // same title, artist and year (then nothing picks one).
    for ((a, id_songs), key_songs) in sample.iter().zip(&by_id).zip(&by_key) {
        let twins = all_albums
            .iter()
            .filter(|b| {
                am_library::fold(&b.name) == am_library::fold(&a.name)
                    && am_library::fold(&b.artist) == am_library::fold(&a.artist)
            })
            .count();
        if twins == 1 {
            assert_eq!(names(key_songs), names(id_songs), "album {:?}", a.name);
        }
    }
    assert!(long_hits.contains(target), "the 32-term query misses its own song");

    // Every search result equals a brute-force scan of all 50,000 songs, at both page sizes,
    // and so do a sample of the adversarial queries (the ranked walk's early stop).
    let reference = Reference::new(&source.songs);
    let check = |q: &str, limit: usize, hits: &[am_library::Song]| {
        let want: Vec<&Option<String>> =
            reference.search(q, limit).into_iter().map(|i| &source.songs[i].library_id).collect();
        let got: Vec<&Option<String>> = hits.iter().map(|s| &s.library_id).collect();
        assert_eq!(got, want, "query {q:?} at limit {limit}");
    };
    for (limit, results) in SEARCH_LIMITS.into_iter().zip(&results_by_limit) {
        let mut nonempty = 0;
        for (q, hits) in qs.iter().zip(results) {
            check(q, limit, hits);
            if !hits.is_empty() {
                nonempty += 1;
            }
        }
        assert!(nonempty >= 150, "only {nonempty} of 200 queries found anything");
    }
    for q in hard.iter().step_by(7) {
        check(q, 500, &lib.search(q, 500).unwrap());
    }
    check(&long_query, 500, &long_hits);
}

/// The TUI asks for 500 results; 100 is a smaller page.
const SEARCH_LIMITS: [usize; 2] = [500, 100];

struct Percentiles {
    label: String,
    count: usize,
    p50: Duration,
    p95: Duration,
    p99: Duration,
    max: Duration,
    slowest: String,
}

impl Percentiles {
    fn new(label: &str, queries: &[String], times: &[Duration]) -> Percentiles {
        let mut sorted = times.to_vec();
        sorted.sort();
        let at = |pct: usize| sorted[(sorted.len() * pct).div_ceil(100) - 1];
        let max = *sorted.last().unwrap();
        let slowest = queries[times.iter().position(|&d| d == max).unwrap()].clone();
        Percentiles {
            label: label.to_string(),
            count: times.len(),
            p50: at(50),
            p95: at(95),
            p99: at(99),
            max,
            slowest,
        }
    }
}

impl std::fmt::Display for Percentiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} over {} queries: p50 {:.3} ms, p95 {:.3} ms, p99 {:.3} ms, max {:.3} ms ({:?})",
            self.label,
            self.count,
            ms(self.p50),
            ms(self.p95),
            ms(self.p99),
            ms(self.max),
            self.slowest
        )
    }
}
