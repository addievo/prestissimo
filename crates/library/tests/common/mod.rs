//! Test helpers: a fake [`LibrarySource`], a deterministic synthetic library at the size of a
//! large real one, and a brute-force reference for search results.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use prestissimo_library::{fold, Album, LibrarySource, Playlist, Song};
use anyhow::{bail, Result};

/// Serializes the tests of one binary, so the budget measurements never share the CPU with a
/// sibling test.
pub fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------------------------
// Fake source

#[derive(Clone, Default)]
pub struct FakeSource {
    pub songs: Vec<Song>,
    pub albums: Vec<Album>,
    pub playlists: Vec<Playlist>,
    /// Tracks of `playlists[i]`.
    pub tracks: Vec<Vec<Song>>,
    /// Fail when asked for the tracks of this playlist index.
    pub fail_on_playlist: Option<usize>,
}

impl LibrarySource for FakeSource {
    fn songs(&self, progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<Vec<Song>> {
        // Apple pages library songs 100 at a time.
        let total = Some(self.songs.len());
        let mut done = 0;
        while done < self.songs.len() {
            progress(done, total);
            done += 100;
        }
        progress(self.songs.len(), total);
        Ok(self.songs.clone())
    }

    fn albums(&self) -> Result<Vec<Album>> {
        Ok(self.albums.clone())
    }

    fn playlists(&self) -> Result<Vec<Playlist>> {
        Ok(self.playlists.clone())
    }

    fn playlist_tracks(&self, playlist: &Playlist) -> Result<Vec<Song>> {
        let Some(i) = self.playlists.iter().position(|p| {
            p.library_id == playlist.library_id && p.catalog_id == playlist.catalog_id
        }) else {
            bail!("unknown playlist {:?}", playlist.name);
        };
        if self.fail_on_playlist == Some(i) {
            bail!("simulated network failure on playlist {i}");
        }
        Ok(self.tracks[i].clone())
    }
}

/// A minimal song.
pub fn song(id: &str, name: &str, artist: &str, album: &str) -> Song {
    Song {
        catalog_id: Some(format!("c{id}")),
        library_id: Some(format!("i.{id}")),
        name: name.to_string(),
        artist: artist.to_string(),
        album: album.to_string(),
        duration_ms: 200_000,
        ..Song::default()
    }
}

pub fn album(id: &str, name: &str, artist: &str, year: Option<u16>) -> Album {
    Album {
        catalog_id: Some(format!("ca{id}")),
        library_id: Some(format!("l.{id}")),
        name: name.to_string(),
        artist: artist.to_string(),
        year,
        ..Album::default()
    }
}

pub fn playlist(id: &str, name: &str) -> Playlist {
    Playlist {
        library_id: Some(format!("p.{id}")),
        name: name.to_string(),
        can_edit: true,
        ..Playlist::default()
    }
}

pub fn names(songs: &[Song]) -> Vec<&str> {
    songs.iter().map(|s| s.name.as_str()).collect()
}

// ---------------------------------------------------------------------------------------------
// Temporary database files

pub struct TempDb {
    pub path: PathBuf,
}

impl TempDb {
    pub fn new(tag: &str) -> TempDb {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "prestissimo-library-test-{}-{}-{n}-{nanos}",
            tag,
            std::process::id()
        ));
        TempDb { path: dir.join("library.db") }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Deterministic randomness

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    /// splitmix64
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    pub fn range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        lo + self.below(hi_inclusive - lo + 1)
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    /// Skewed toward the front of the slice, like word and artist popularity.
    pub fn skewed<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let u = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        let i = ((u * u) * items.len() as f64) as usize;
        &items[i.min(items.len() - 1)]
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

// ---------------------------------------------------------------------------------------------
// Synthetic library

const COMMON: &[&str] = &[
    "love", "you", "me", "my", "the", "in", "of", "to", "night", "heart", "baby", "girl", "boy",
    "dance", "fire", "time", "dream", "light", "home", "world", "star", "blue", "day", "run",
    "rain", "summer", "sun", "moon", "sky", "life", "way", "back", "down", "up", "go", "come",
    "feel", "good", "bad", "true", "free", "wild", "young", "old", "little", "big", "high", "low",
    "sweet", "crazy", "lonely", "golden", "broken", "forever", "never", "always", "again",
    "tonight", "tomorrow", "yesterday", "money", "gold", "diamond", "river", "ocean", "sea",
    "road", "city", "street", "town", "house", "door", "window", "ice", "snow", "storm",
    "thunder", "lightning", "wind", "shadow", "ghost", "angel", "devil", "heaven", "paradise",
    "kiss", "touch", "hold", "hand", "eyes", "face", "body", "soul", "mind", "head", "cry",
    "smile", "tears", "laugh", "song", "music", "radio", "party", "club", "beat", "rhythm",
    "rock", "roll", "blues", "jazz", "funk", "disco", "electric", "neon", "midnight", "morning",
    "evening", "sunset", "sunrise", "september", "october", "december", "july", "california",
    "london", "paris", "tokyo", "berlin", "wonder", "magic", "mystery", "secret", "story",
    "letter", "promise", "memory", "echo", "silence", "voice", "word", "name", "king", "queen",
    "prince", "lady", "man", "woman", "people", "friend", "lover", "stranger", "hero", "rebel",
    "runaway", "highway", "train", "car", "flying", "falling", "rising", "burning", "dancing",
    "running", "waiting", "dreaming", "thinking", "talking", "walking", "breaking", "shining",
    "don't", "can't", "won't", "i'm", "it's", "we're", "rock'n'roll", "hip-hop", "r&b",
];

const ACCENTED: &[&str] = &[
    "Beyonc\u{e9}", "Bj\u{f6}rk", "Mot\u{f6}rhead", "Sigur R\u{f3}s", "C\u{e9}line", "Ros\u{e9}",
    "Am\u{e9}lie", "Se\u{f1}orita", "Caf\u{e9}", "D\u{e9}j\u{e0} Vu", "Na\u{ef}ve", "S\u{e3}o Paulo",
    "Z\u{fc}rich", "\u{c5}ngstr\u{f6}m", "Dvo\u{159}\u{e1}k", "\u{141}\u{f3}d\u{17a}",
];

const GENRES: &[&str] = &[
    "Pop", "Rock", "Alternative", "Hip-Hop/Rap", "R&B/Soul", "Electronic", "Dance", "Jazz",
    "Classical", "Country", "Indie Pop", "Metal", "Soundtrack", "K-Pop", "Latin",
];

fn title_case(word: &str) -> String {
    let mut c = word.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

fn vocabulary(rng: &mut Rng) -> Vec<String> {
    const ONSETS: &[&str] = &[
        "b", "c", "d", "f", "g", "h", "j", "k", "l", "m", "n", "p", "r", "s", "t", "v", "w", "z",
        "br", "cr", "dr", "fl", "gr", "kr", "pl", "pr", "sh", "sk", "sl", "st", "str", "th", "tr",
        "",
    ];
    const VOWELS: &[&str] = &["a", "e", "i", "o", "u", "ai", "ea", "ou", "oo", "y"];
    const CODAS: &[&str] = &["", "", "n", "r", "s", "l", "m", "x", "nd", "st", "ck"];
    let mut words: Vec<String> = COMMON.iter().map(|w| w.to_string()).collect();
    for _ in 0..3500 {
        let syllables = rng.range(1, 3);
        let mut w = String::new();
        for _ in 0..syllables {
            w.push_str(rng.pick(ONSETS));
            w.push_str(rng.pick(VOWELS));
            w.push_str(rng.pick(CODAS));
        }
        if rng.chance(4) {
            w = w.replacen('e', "\u{e9}", 1).replacen('o', "\u{f6}", 1);
        }
        words.push(w);
    }
    words
}

fn phrase(rng: &mut Rng, words: &[String], min: usize, max: usize) -> String {
    let n = rng.range(min, max);
    let mut out = String::new();
    for i in 0..n {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&title_case(rng.skewed(words)));
    }
    out
}

fn iso_date(rng: &mut Rng) -> String {
    format!(
        "20{:02}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        rng.range(12, 26),
        rng.range(1, 12),
        rng.range(1, 28),
        rng.below(24),
        rng.below(60),
        rng.below(60)
    )
}

fn artwork(rng: &mut Rng) -> String {
    format!(
        "https://is1-ssl.mzstatic.com/image/thumb/Music1{:02}/v4/{:02x}/{:02x}/{:02x}/{:016x}/{}.jpg/{{w}}x{{h}}bb.jpg",
        rng.below(30),
        rng.below(256),
        rng.below(256),
        rng.below(256),
        rng.next(),
        rng.range(100_000, 999_999)
    )
}

pub struct BigLibrary {
    pub source: FakeSource,
    /// Library id of the 5,000-track playlist.
    pub big_playlist: String,
    pub words: Vec<String>,
}

/// 50,000 songs on 4,000 albums by 2,500 artists, 300 playlists averaging 60 tracks, plus one
/// 5,000-track playlist with duplicates.
pub fn big_library(seed: u64) -> BigLibrary {
    const SONGS: usize = 50_000;
    const ALBUMS: usize = 4_000;
    const ARTISTS: usize = 2_500;
    const PLAYLISTS: usize = 300;
    const BIG_PLAYLIST: usize = 5_000;

    let mut rng = Rng::new(seed);
    let words = vocabulary(&mut rng);

    let mut artists: Vec<String> = Vec::with_capacity(ARTISTS);
    for i in 0..ARTISTS {
        let mut name = if i < ACCENTED.len() {
            ACCENTED[i].to_string()
        } else {
            phrase(&mut rng, &words, 1, 3)
        };
        if rng.chance(8) {
            name = format!("The {name}");
        }
        artists.push(name);
    }

    let mut albums = Vec::with_capacity(ALBUMS);
    for i in 0..ALBUMS {
        let artist = rng.skewed(&artists).clone();
        let mut name = phrase(&mut rng, &words, 1, 4);
        if rng.chance(5) {
            name.push_str(" (Deluxe Edition)");
        }
        albums.push(Album {
            catalog_id: Some(format!("{}", 1_000_000_000 + i)),
            library_id: Some(format!("l.{i:08X}")),
            name,
            artist,
            year: if rng.chance(90) { Some(rng.range(1960, 2026) as u16) } else { None },
            track_count: Some(13),
            artwork: Some(artwork(&mut rng)),
            date_added: Some(iso_date(&mut rng)),
        });
    }

    let mut songs = Vec::with_capacity(SONGS);
    for i in 0..SONGS {
        let a = i * ALBUMS / SONGS;
        let first = (a * SONGS).div_ceil(ALBUMS);
        let track = (i - first) as u32 + 1;
        let album = &albums[a];
        let featured = rng.chance(10);
        let mut name = phrase(&mut rng, &words, 1, 5);
        if rng.chance(8) {
            name.push_str(" (Live)");
        }
        if featured {
            name = format!("{name} (feat. {})", rng.skewed(&artists));
        }
        if rng.chance(3) {
            name.push_str(" - Remastered 2011");
        }
        let two_discs = a % 10 == 0 && track > 6;
        songs.push(Song {
            catalog_id: if rng.chance(95) { Some(format!("{}", 1_500_000_000 + i)) } else { None },
            library_id: Some(format!("i.{i:08X}")),
            name,
            artist: if rng.chance(7) {
                format!("{} & {}", album.artist, rng.skewed(&artists))
            } else {
                album.artist.clone()
            },
            album: album.name.clone(),
            album_artist: if rng.chance(70) { Some(album.artist.clone()) } else { None },
            duration_ms: rng.range(90_000, 420_000) as u32,
            track_number: Some(if two_discs { track - 6 } else { track }),
            disc_number: Some(if two_discs { 2 } else { 1 }),
            year: album.year,
            genre: Some(rng.pick(GENRES).to_string()),
            artwork: album.artwork.clone(),
            explicit: rng.chance(15),
            date_added: if rng.chance(98) { Some(iso_date(&mut rng)) } else { None },
        });
    }

    let mut playlists = Vec::with_capacity(PLAYLISTS + 1);
    let mut tracks = Vec::with_capacity(PLAYLISTS + 1);
    for i in 0..PLAYLISTS {
        let len = rng.range(20, 100);
        playlists.push(Playlist {
            library_id: Some(format!("p.{i:08X}")),
            catalog_id: if rng.chance(10) { Some(format!("pl.{i:016x}")) } else { None },
            name: phrase(&mut rng, &words, 1, 3),
            description: if rng.chance(30) { Some(phrase(&mut rng, &words, 3, 12)) } else { None },
            curator: None,
            artwork: Some(artwork(&mut rng)),
            track_count: Some(len as u32),
            last_modified: Some(iso_date(&mut rng)),
            can_edit: true,
        });
        tracks.push((0..len).map(|_| rng.pick(&songs).clone()).collect::<Vec<_>>());
    }
    let big_playlist = "p.EVERYTHING".to_string();
    playlists.push(Playlist {
        library_id: Some(big_playlist.clone()),
        catalog_id: None,
        name: "Everything".to_string(),
        description: Some("All the things, some twice".to_string()),
        curator: Some("Me".to_string()),
        artwork: None,
        track_count: Some(BIG_PLAYLIST as u32),
        last_modified: Some(iso_date(&mut rng)),
        can_edit: true,
    });
    let mut big: Vec<Song> = Vec::with_capacity(BIG_PLAYLIST);
    for i in 0..BIG_PLAYLIST {
        if i % 50 == 49 {
            let again = big[rng.below(big.len())].clone();
            big.push(again);
        } else {
            big.push(rng.pick(&songs).clone());
        }
    }
    tracks.push(big);

    BigLibrary {
        source: FakeSource { songs, albums, playlists, tracks, fail_on_playlist: None },
        big_playlist,
        words,
    }
}

/// 200 varied queries: 1 to 3 terms, each a 1 to 6 letter prefix. Most are built from one
/// song's own words (what a user looking for that song types), the rest from random words.
pub fn queries(lib: &BigLibrary, count: usize, seed: u64) -> Vec<String> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        let terms = rng.range(1, 3);
        let mut q = String::new();
        let song = rng.pick(&lib.source.songs).clone();
        let from_song = rng.chance(75);
        for t in 0..terms {
            let word = if from_song {
                let field = match (t, rng.below(100)) {
                    (0, r) if r < 60 => &song.name,
                    (_, r) if r < 40 => &song.name,
                    (_, r) if r < 75 => &song.artist,
                    _ => &song.album,
                };
                let folded = fold(field);
                let tokens: Vec<&str> = folded.split(' ').filter(|t| !t.is_empty()).collect();
                if tokens.is_empty() {
                    continue;
                }
                rng.pick(&tokens).to_string()
            } else {
                fold(rng.pick(&lib.words))
            };
            let chars: Vec<char> = word.chars().collect();
            if chars.is_empty() {
                continue;
            }
            let len = rng.range(1, 6).min(chars.len());
            if !q.is_empty() {
                q.push(' ');
            }
            q.extend(&chars[..len]);
        }
        if !q.is_empty() {
            out.push(q);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Reference search

/// Tokens of one field as the index holds them: the folded words; for words punctuation split,
/// the glued form; for words with an apostrophe inside, the parts after the first one that has
/// letters, except single letters and the contraction endings `ll`, `re` and `ve`.
pub fn index_tokens(field: &str) -> Vec<String> {
    let folded = fold(field);
    let mut tokens: Vec<String> =
        folded.split(' ').filter(|t| !t.is_empty()).map(str::to_string).collect();
    for word in field.split_whitespace() {
        let f = fold(word);
        if f.contains(' ') {
            tokens.push(f.replace(' ', ""));
        }
        let apostrophe = |c: char| "'`\u{2018}\u{2019}\u{201B}\u{02BC}\u{02B9}\u{00B4}\u{2032}\u{FF07}".contains(c);
        let parts: Vec<String> = word.split(apostrophe).map(fold).collect();
        if let Some(first) = parts.iter().position(|p| !p.is_empty()) {
            for part in &parts[first + 1..] {
                for t in part.split(' ') {
                    if t.chars().count() >= 2 && !["ll", "re", "ve"].contains(&t) {
                        tokens.push(t.to_string());
                    }
                }
            }
        }
    }
    tokens
}

pub struct Reference {
    /// Per song: tokens of name, artist, album; name length; folded name, artist, album.
    rows: Vec<([Vec<String>; 3], usize, String, String, String)>,
}

impl Reference {
    pub fn new(songs: &[Song]) -> Reference {
        let rows = songs
            .iter()
            .map(|s| {
                (
                    [index_tokens(&s.name), index_tokens(&s.artist), index_tokens(&s.album)],
                    s.name.chars().count(),
                    fold(&s.name),
                    fold(&s.artist),
                    fold(&s.album),
                )
            })
            .collect();
        Reference { rows }
    }

    /// Indices into the source songs of the expected results, best first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<usize> {
        let folded = fold(query);
        let mut terms: Vec<&str> = Vec::new();
        for t in folded.split(' ') {
            if !t.is_empty() && !terms.contains(&t) {
                terms.push(t);
            }
        }
        // More distinct terms than the library accepts: nothing (see `search::MAX_TERMS`).
        if terms.is_empty() || terms.len() > 32 || limit == 0 {
            return Vec::new();
        }
        let mut hits: Vec<(u32, usize)> = Vec::new();
        'songs: for (i, (fields, ..)) in self.rows.iter().enumerate() {
            let mut score = 0u32;
            for term in &terms {
                let best = fields
                    .iter()
                    .position(|tokens| tokens.iter().any(|tok| tok.starts_with(term)));
                match best {
                    Some(col) => score += col as u32,
                    None => continue 'songs,
                }
            }
            hits.push((score, i));
        }
        hits.sort_by(|&(sa, a), &(sb, b)| {
            let (x, y) = (&self.rows[a], &self.rows[b]);
            sa.cmp(&sb)
                .then(x.1.cmp(&y.1))
                .then_with(|| x.2.cmp(&y.2))
                .then_with(|| x.3.cmp(&y.3))
                .then_with(|| x.4.cmp(&y.4))
                .then(a.cmp(&b))
        });
        hits.into_iter().take(limit).map(|(_, i)| i).collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Budgets, shared by the read-write suite (library.rs) and the read-only one (read_only.rs), so
// both hold a 50,000-song library to the same numbers

/// A full 50,000-song sync, fetching included.
pub const SYNC_BUDGET: std::time::Duration = std::time::Duration::from_millis(2500);
/// Opening an existing 50,000-song library.
pub const OPEN_BUDGET: std::time::Duration = std::time::Duration::from_millis(30);
/// The 95th percentile of a search over it.
pub const SEARCH_P95_BUDGET: std::time::Duration = std::time::Duration::from_millis(5);
/// The first open after an unclean exit left a full-library WAL behind: recovery, not a clean
/// open.
pub const RECOVERY_OPEN_BUDGET: std::time::Duration = std::time::Duration::from_millis(60);

pub fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Bytes in the WAL next to `db` (0 when there is none).
pub fn wal_len(db: &Path) -> u64 {
    std::fs::metadata(db.with_extension("db-wal")).map(|m| m.len()).unwrap_or(0)
}
