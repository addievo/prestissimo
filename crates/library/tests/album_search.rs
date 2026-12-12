//! Library album search: which albums match, in what order, and that the in-memory album index
//! follows every sync (on this connection or another). The big-library case checks a 50,000-song
//! library against a brute-force reference.

mod common;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use common::*;
use prestissimo_library::{fold, Album, Library};

fn sync(lib: &mut Library, source: &FakeSource) {
    lib.sync(source, &mut |_| {}).expect("sync");
}

fn with_albums(albums: Vec<Album>) -> Library {
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &FakeSource { albums, ..FakeSource::default() });
    lib
}

fn titles(albums: &[Album]) -> Vec<&str> {
    albums.iter().map(|a| a.name.as_str()).collect()
}

fn found(lib: &Library, query: &str, limit: usize) -> Vec<String> {
    lib.search_albums(query, limit).unwrap().into_iter().map(|a| a.name).collect()
}

#[test]
fn every_term_must_match_the_title_or_the_artist_as_a_prefix() {
    let _g = serial();
    let lib = with_albums(vec![
        album("1", "Abbey Road", "The Beatles", Some(1969)),
        album("2", "Let It Be", "The Beatles", Some(1970)),
        album("3", "Gold", "ABBA", Some(1992)),
        album("4", "Road to Nowhere", "Talking Heads", Some(1985)),
        album("5", "Glove", "Nobody", None),
    ]);
    // A title word, an artist word, or one of each.
    assert_eq!(found(&lib, "abbey", 10), ["Abbey Road"]);
    assert_eq!(found(&lib, "beatles", 10), ["Let It Be", "Abbey Road"]);
    assert_eq!(found(&lib, "abba gold", 10), ["Gold"]);
    assert_eq!(found(&lib, "road beatles", 10), ["Abbey Road"]);
    // Prefixes of words, never substrings: "oad" and "love" ("Glove") find nothing.
    assert_eq!(found(&lib, "ro", 10), ["Abbey Road", "Road to Nowhere"]);
    assert!(found(&lib, "oad", 10).is_empty());
    assert!(found(&lib, "love", 10).is_empty());
    // Every term counts.
    assert!(found(&lib, "abbey zzz", 10).is_empty());
    assert!(found(&lib, "gold beatles", 10).is_empty());
    // Repeated whitespace and terms are harmless; the whole album comes back.
    let gold = lib.search_albums("  gold  GOLD abba ", 10).unwrap();
    assert_eq!(gold.len(), 1);
    assert_eq!(gold[0], album("3", "Gold", "ABBA", Some(1992)));
}

#[test]
fn title_matches_rank_above_artist_only_ones_then_shorter_titles() {
    let _g = serial();
    let lib = with_albums(vec![
        album("1", "Greatest Hits", "Halo Band", None), // artist only
        album("2", "Halo (Deluxe Edition)", "Someone", None),
        album("3", "Halo", "Someone Else", None),
        album("4", "Halogen", "Zed", None),
        album("5", "Unrelated", "Other", None),
    ]);
    assert_eq!(found(&lib, "halo", 10), ["Halo", "Halogen", "Halo (Deluxe Edition)", "Greatest Hits"]);
    // A smaller page keeps the best of them.
    assert_eq!(found(&lib, "halo", 2), ["Halo", "Halogen"]);

    // Several terms: each scores the best column it hit; fewer artist-only terms come first.
    let lib = with_albums(vec![
        album("1", "Gold", "ABBA", None),                     // gold title, abba artist: 1
        album("2", "ABBA Gold Hits", "Tribute Band", None),   // both in the title: 0
        album("3", "Arrival", "ABBA Gold Orchestra", None),   // both artist only: 2
        album("4", "Golden ABBA", "ABBA", None),              // both in the title: 0, shorter
        album("5", "Gold", "Someone", None),                  // no abba: excluded
    ]);
    assert_eq!(found(&lib, "abba gold", 10), ["Golden ABBA", "ABBA Gold Hits", "Gold", "Arrival"]);
    assert_eq!(found(&lib, "gold abba", 10), found(&lib, "abba gold", 10), "term order does not matter");
}

#[test]
fn album_search_folds_like_song_search() {
    let _g = serial();
    let lib = with_albums(vec![
        album("1", "Homogenic", "Bj\u{f6}rk", Some(1997)),
        album("2", "Ace of Spades", "Mot\u{f6}rhead", Some(1980)),
        album("3", "Don't Stop", "Someone", None),
        album("4", "Back in Black", "AC/DC", Some(1980)),
        album("5", "Voodoo", "D\u{2019}Angelo", Some(2000)),
        album("6", "Caf\u{e9} Del Mar", "Various Artists", None),
    ]);
    assert_eq!(found(&lib, "bjork", 10), ["Homogenic"]);
    assert_eq!(found(&lib, "BJ\u{d6}RK", 10), ["Homogenic"]);
    assert_eq!(found(&lib, "motorhead ace", 10), ["Ace of Spades"]);
    assert_eq!(found(&lib, "dont", 10), ["Don't Stop"]);
    assert_eq!(found(&lib, "don\u{2019}t stop", 10), ["Don't Stop"]);
    assert_eq!(found(&lib, "acdc", 10), ["Back in Black"]);
    assert_eq!(found(&lib, "ac/dc black", 10), ["Back in Black"]);
    assert_eq!(found(&lib, "angelo", 10), ["Voodoo"]);
    assert_eq!(found(&lib, "cafe", 10), ["Caf\u{e9} Del Mar"]);
    // FTS5 syntax is plain text here too.
    for q in ["\"", "a OR b", "NOT x", "x*", "{name}:x", "^x", "-x"] {
        lib.search_albums(q, 10).unwrap_or_else(|e| panic!("query {q:?} failed: {e}"));
    }
}

#[test]
fn empty_queries_zero_limits_and_too_many_terms_find_no_albums() {
    let _g = serial();
    let words = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
        "sierra", "tango", "uniform", "victor", "whiskey", "xray", "yankee", "zulu", "one",
        "two", "three", "four", "five", "six", "seven",
    ];
    let long_title = words.join(" ");
    let lib = with_albums(vec![album("1", &long_title, "Band", None), album("2", "Other", "B", None)]);
    assert!(lib.search_albums("", 10).unwrap().is_empty());
    assert!(lib.search_albums("  \t ", 10).unwrap().is_empty());
    assert!(lib.search_albums("!!! --", 10).unwrap().is_empty());
    assert!(lib.search_albums("alpha", 0).unwrap().is_empty());
    // Thirty-two distinct terms still search; more return nothing rather than ignore some.
    let q32 = words[..32].join(" ");
    assert_eq!(found(&lib, &q32, 10), [long_title.as_str()]);
    assert!(lib.search_albums(&format!("{q32} seven"), 10).unwrap().is_empty());
    assert_eq!(found(&lib, &format!("{q32} alpha"), 10), [long_title.as_str()], "a repeat is not a new term");
    // An empty library answers too.
    let empty = Library::open_in_memory().unwrap();
    assert!(empty.search_albums("alpha", 10).unwrap().is_empty());
}

#[test]
fn album_search_follows_every_sync_on_this_connection_and_on_another() {
    let _g = serial();
    let db = TempDb::new("album-search");
    let mut writer = Library::open(db.path()).unwrap();
    sync(&mut writer, &FakeSource { albums: vec![album("1", "First Light", "Dawn", None)], ..FakeSource::default() });
    let reader = Library::open(db.path()).unwrap();
    assert_eq!(titles(&reader.search_albums("first", 10).unwrap()), ["First Light"]);
    assert_eq!(titles(&writer.search_albums("first", 10).unwrap()), ["First Light"]);

    // A sync through the writer: its own index is dropped, the reader sees the commit.
    let next = FakeSource {
        albums: vec![album("2", "Second Wind", "Dawn", None), album("3", "First Again", "Dusk", None)],
        ..FakeSource::default()
    };
    sync(&mut writer, &next);
    for lib in [&writer, &reader] {
        assert_eq!(found(lib, "first", 10), ["First Again"]);
        assert_eq!(found(lib, "dawn", 10), ["Second Wind"]);
    }
    // And a read-only connection (another process's) searches albums the same way.
    let read_only = Library::open_read_only(db.path()).unwrap();
    assert_eq!(found(&read_only, "dusk", 10), ["First Again"]);
    sync(&mut writer, &FakeSource::default());
    assert!(reader.search_albums("first", 10).unwrap().is_empty());
    assert!(read_only.search_albums("first", 10).unwrap().is_empty());
    drop(read_only);
}

#[test]
fn owned_albums_are_found_by_catalogue_id_or_by_folded_title_and_artist() {
    let _g = serial();
    let db = TempDb::new("owned-albums");
    let mut writer = Library::open(db.path()).unwrap();
    sync(
        &mut writer,
        &FakeSource {
            albums: vec![
                album("1", "The Wall", "Pink Floyd", Some(1979)),
                album("2", "Homogenic", "Bj\u{f6}rk", Some(1997)),
                // Added from a CD: no catalogue id.
                Album { catalog_id: None, ..album("3", "Animals", "Pink Floyd", Some(1977)) },
            ],
            ..FakeSource::default()
        },
    );
    let apple = |id: &str, name: &str, artist: &str| Album { catalog_id: Some(id.into()), library_id: None, ..album("x", name, artist, None) };
    let asked = [
        apple("ca1", "The Wall (Remastered)", "Pink Floyd"), // its catalogue id
        apple("am2", "HOMOGENIC", "Bjork"),                  // folded title and artist
        apple("am3", "Animals!", "pink floyd"),
        apple("am4", "Meddle", "Pink Floyd"),                // not in the library
        apple("am5", "The Wall", "Roger Waters"),            // another artist's
    ];
    assert_eq!(writer.owned_albums(&asked).unwrap(), [true, true, true, false, false]);
    assert!(writer.owned_albums(&[]).unwrap().is_empty());
    // Whatever album search shows for a query: this needs no search first, and no match.
    let reader = Library::open(db.path()).unwrap();
    assert_eq!(reader.owned_albums(&asked).unwrap(), [true, true, true, false, false]);
    // It follows a sync, on this connection and on another.
    sync(&mut writer, &FakeSource { albums: vec![album("4", "Meddle", "Pink Floyd", None)], ..FakeSource::default() });
    for lib in [&writer, &reader] {
        assert_eq!(lib.owned_albums(&asked).unwrap(), [false, false, false, true, false]);
    }
    assert_eq!(Library::open_in_memory().unwrap().owned_albums(&asked).unwrap(), [false; 5]);
}

/// The albums as the reference reads them: per album (in browse order) the tokens of its
/// title and artist as the song index holds them, its title length, its folded title and artist.
struct Reference {
    rows: Vec<(Vec<String>, Vec<String>, usize, String, String)>,
}

impl Reference {
    fn new(albums: &[Album]) -> Reference {
        let rows = albums
            .iter()
            .map(|a| (index_tokens(&a.name), index_tokens(&a.artist), a.name.chars().count(), fold(&a.name), fold(&a.artist)))
            .collect();
        Reference { rows }
    }

    /// The expected album search, best first, as positions in the browse order: brute force
    /// over the same tokens.
    fn search(&self, query: &str, limit: usize) -> Vec<usize> {
        let folded = fold(query);
        let mut terms: Vec<&str> = Vec::new();
        for t in folded.split(' ') {
            if !t.is_empty() && !terms.contains(&t) {
                terms.push(t);
            }
        }
        if terms.is_empty() || terms.len() > 32 {
            return Vec::new();
        }
        let mut hits: Vec<(u32, usize)> = Vec::new();
        'albums: for (i, (title, artist, ..)) in self.rows.iter().enumerate() {
            let mut score = 0;
            for term in &terms {
                if title.iter().any(|t| t.starts_with(term)) {
                    continue;
                }
                if artist.iter().any(|t| t.starts_with(term)) {
                    score += 1;
                    continue;
                }
                continue 'albums;
            }
            hits.push((score, i));
        }
        hits.sort_by(|&(sa, a), &(sb, b)| {
            let (x, y) = (&self.rows[a], &self.rows[b]);
            sa.cmp(&sb)
                .then(x.2.cmp(&y.2))
                .then_with(|| x.3.cmp(&y.3))
                .then_with(|| x.4.cmp(&y.4))
                .then(a.cmp(&b))
        });
        hits.into_iter().take(limit).map(|(_, i)| i).collect()
    }
}

/// The big library (50,000 songs on 4,000 albums) synced, its albums in browse order, and 300
/// queries as people type them: 1 to 3 terms, each a 1 to 6 letter prefix of a word of one
/// album's title or artist, now and then a random word instead.
struct Big {
    lib: Library,
    albums: Vec<Album>,
    queries: Vec<String>,
}

fn big() -> Big {
    let data = big_library(11);
    let mut lib = Library::open_in_memory().unwrap();
    sync(&mut lib, &data.source);
    let albums = lib.albums(0, 100_000).unwrap();
    assert_eq!(albums.len(), 4_000);
    let mut rng = Rng::new(23);
    let mut queries: Vec<String> = Vec::new();
    while queries.len() < 300 {
        let a = rng.pick(&albums).clone();
        let mut q = String::new();
        for _ in 0..rng.range(1, 3) {
            let word = if rng.chance(80) {
                let field = if rng.chance(60) { &a.name } else { &a.artist };
                let folded = fold(field);
                let tokens: Vec<&str> = folded.split(' ').filter(|t| !t.is_empty()).collect();
                if tokens.is_empty() {
                    continue;
                }
                rng.pick(&tokens).to_string()
            } else {
                fold(rng.pick(&data.words))
            };
            let chars: Vec<char> = word.chars().collect();
            if chars.is_empty() {
                continue;
            }
            if !q.is_empty() {
                q.push(' ');
            }
            q.extend(&chars[..rng.range(1, 6).min(chars.len())]);
        }
        if !q.is_empty() {
            queries.push(q);
        }
    }
    Big { lib, albums, queries }
}

/// Correctness only: the wall clock is `budget_album_search_over_the_big_library`'s.
#[test]
fn album_search_over_the_big_library_agrees_with_a_brute_force_reference() {
    let _g = serial();
    let Big { lib, albums, queries } = big();
    let position: HashMap<&str, usize> =
        albums.iter().enumerate().map(|(i, a)| (a.library_id.as_deref().unwrap(), i)).collect();
    let reference = Reference::new(&albums);
    let first = lib.search_albums(&queries[0], 25).unwrap();
    let mut nonempty = 0;
    for (n, q) in queries.iter().enumerate() {
        for limit in [25, 1_000] {
            let got = lib.search_albums(q, limit).unwrap();
            let got: Vec<usize> = got.iter().map(|a| position[a.library_id.as_deref().unwrap()]).collect();
            let want = reference.search(q, limit);
            assert_eq!(got, want, "query {n} {q:?}, limit {limit}");
            if limit == 25 && !got.is_empty() {
                nonempty += 1;
            }
        }
    }
    assert_eq!(first, lib.search_albums(&queries[0], 25).unwrap());
    // Most queries come from an album's own words, so most find it (random words often do not).
    assert!(nonempty >= 200, "only {nonempty} of 300 queries found an album");

    // Every library album is owned, by its catalogue id or its title and artist; albums that
    // match neither are not.
    let owned = lib.owned_albums(&albums).unwrap();
    assert!(owned.iter().all(|&o| o));
    let renamed: Vec<Album> = albums
        .iter()
        .take(500)
        .map(|a| Album { catalog_id: Some(format!("other-{}", a.name)), name: a.name.to_uppercase(), ..a.clone() })
        .collect();
    assert!(lib.owned_albums(&renamed).unwrap().iter().all(|&o| o), "same title and artist, folded");
    let strangers: Vec<Album> = albums
        .iter()
        .take(500)
        .map(|a| Album { catalog_id: Some(format!("other-{}", a.name)), name: format!("{} zzqx", a.name), ..a.clone() })
        .collect();
    assert!(lib.owned_albums(&strangers).unwrap().iter().all(|&o| !o));
}

/// The wall clock of album search over the big library (skipped with the other budgets while
/// the machine is busy): the first search builds the index from 4,000 albums, the rest scan it.
/// Loose bounds that only catch a pathological slowdown.
#[test]
fn budget_album_search_over_the_big_library() {
    let _g = serial();
    let Big { lib, albums, queries } = big();
    let t = Instant::now();
    lib.search_albums(&queries[0], 25).unwrap();
    let build = t.elapsed();
    let mut slowest = Duration::ZERO;
    for q in &queries {
        for limit in [25, 1_000] {
            let t = Instant::now();
            lib.search_albums(q, limit).unwrap();
            slowest = slowest.max(t.elapsed());
        }
    }
    let t = Instant::now();
    lib.owned_albums(&albums[..25]).unwrap();
    let owned = t.elapsed();
    eprintln!("album search over 4,000 albums: first (with the index build) {build:?}, slowest after {slowest:?}, owned of 25 {owned:?}");
    assert!(build < Duration::from_millis(500), "building the album index took {build:?}");
    assert!(slowest < Duration::from_millis(50), "an album search took {slowest:?}");
    assert!(owned < Duration::from_millis(50), "looking up 25 albums took {owned:?}");
}
