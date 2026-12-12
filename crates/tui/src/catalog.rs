//! What the TUI browses: the user's library behind [`Catalog`] (the real implementation is
//! `prestissimo_library::Library`, wired at integration), plus [`FakeCatalog`], an in-memory catalogue for
//! tests and the demo library (`PRESTISSIMO_DEMO=1`).

use crate::rng::Rng;
use prestissimo_apple::{Album, Artist, Playlist, Song};
use anyhow::Result;
use std::collections::{HashMap, HashSet};

/// The local library plus catalogue search. Every call is local and fast (SQLite or memory): the
/// UI calls these on its own thread, so an implementation must never wait on the network here.
pub trait Catalog {
    /// Library songs matching every word of `query` (case-insensitive), at most `limit`.
    fn search_local(&self, query: &str, limit: usize) -> Result<Vec<Song>>;
    /// Library albums whose name or album artist matches every word of `query` (one word may
    /// match the name and another the artist), at most `limit`: albums whose words all match
    /// the name first, then those with fewer artist-only words, then shorter names.
    fn search_albums(&self, query: &str, limit: usize) -> Result<Vec<Album>>;
    /// For each of `albums` (Apple Music's), whether the library already holds it: an album with
    /// the same catalogue id, or the same name and album artist folded as search folds them. The
    /// whole library counts, not only the albums a search shows.
    fn owned_albums(&self, albums: &[Album]) -> Result<Vec<bool>>;
    /// Library artists whose name matches every word of `query` (case and accent insensitive),
    /// at most `limit`, best first. They carry their name only. None by default.
    fn search_artists(&self, _query: &str, _limit: usize) -> Result<Vec<Artist>> {
        Ok(Vec::new())
    }
    /// Library playlists whose name matches every word of `query`, at most `limit`, best first.
    /// None by default.
    fn search_playlists(&self, _query: &str, _limit: usize) -> Result<Vec<Playlist>> {
        Ok(Vec::new())
    }
    /// A page of all library songs, sorted by name.
    fn songs(&self, offset: usize, limit: usize) -> Result<Vec<Song>>;
    fn song_count(&self) -> Result<usize>;
    /// A page of library albums, sorted by name.
    fn albums(&self, offset: usize, limit: usize) -> Result<Vec<Album>>;
    /// An album's songs in disc and track order.
    fn album_songs(&self, album: &Album) -> Result<Vec<Song>>;
    fn playlists(&self) -> Result<Vec<Playlist>>;
    fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>>;
    /// When the library last synced with Apple Music ("YYYY-MM-DDTHH:MM:SSZ", UTC), for Settings;
    /// None when it never did or cannot tell (an in-memory catalogue).
    fn last_synced(&self) -> Option<String> {
        None
    }
}

impl<T: Catalog + ?Sized> Catalog for Box<T> {
    fn search_local(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        (**self).search_local(query, limit)
    }
    fn search_albums(&self, query: &str, limit: usize) -> Result<Vec<Album>> {
        (**self).search_albums(query, limit)
    }
    fn owned_albums(&self, albums: &[Album]) -> Result<Vec<bool>> {
        (**self).owned_albums(albums)
    }
    fn search_artists(&self, query: &str, limit: usize) -> Result<Vec<Artist>> {
        (**self).search_artists(query, limit)
    }
    fn search_playlists(&self, query: &str, limit: usize) -> Result<Vec<Playlist>> {
        (**self).search_playlists(query, limit)
    }
    fn songs(&self, offset: usize, limit: usize) -> Result<Vec<Song>> {
        (**self).songs(offset, limit)
    }
    fn song_count(&self) -> Result<usize> {
        (**self).song_count()
    }
    fn albums(&self, offset: usize, limit: usize) -> Result<Vec<Album>> {
        (**self).albums(offset, limit)
    }
    fn album_songs(&self, album: &Album) -> Result<Vec<Song>> {
        (**self).album_songs(album)
    }
    fn playlists(&self) -> Result<Vec<Playlist>> {
        (**self).playlists()
    }
    fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>> {
        (**self).playlist_songs(playlist)
    }
    fn last_synced(&self) -> Option<String> {
        (**self).last_synced()
    }
}

/// An in-memory library. Search scans one contiguous lowercased text (a few MB for 50,000 songs)
/// with the most selective query word, so a keystroke costs a millisecond or two.
#[derive(Default)]
pub struct FakeCatalog {
    /// Sorted by name.
    songs: Vec<Song>,
    /// Per song, lowercased `name US artist US album LF`; `starts` has one extra end offset.
    text: String,
    starts: Vec<usize>,
    /// Sorted by name.
    albums: Vec<Album>,
    /// Per album, its name and artist lowercased (what album search reads).
    album_text: Vec<(String, String)>,
    album_tracks: Vec<Vec<usize>>,
    album_by_id: HashMap<String, usize>,
    /// The albums' catalogue ids and folded (name, artist): what `owned_albums` looks up.
    album_ids: HashSet<String>,
    album_keys: HashSet<(String, String)>,
    /// The names the songs go under (album artist, else artist), one per folded name, with
    /// that folded name: what `search_artists` reads.
    artist_names: Vec<(String, String)>,
    playlists: Vec<Playlist>,
    playlist_tracks: Vec<Vec<usize>>,
}

const FIELD_SEP: char = '\u{1f}';

impl FakeCatalog {
    pub fn empty() -> Self {
        Self::new(Vec::new())
    }

    /// A library of these songs; albums are derived by album name and album artist.
    pub fn new(mut songs: Vec<Song>) -> Self {
        songs.sort_by_cached_key(|s| s.name.to_lowercase());
        let mut text = String::with_capacity(songs.len() * 48);
        let mut starts = Vec::with_capacity(songs.len() + 1);
        for s in &songs {
            starts.push(text.len());
            for (i, field) in [&s.name, &s.artist, &s.album].into_iter().enumerate() {
                if i > 0 {
                    text.push(FIELD_SEP);
                }
                for c in field.chars().filter(|c| !c.is_control()) {
                    text.extend(c.to_lowercase());
                }
            }
            text.push('\n');
        }
        starts.push(text.len());

        let mut key_to_album: HashMap<(String, String), usize> = HashMap::new();
        let mut albums: Vec<Album> = Vec::new();
        let mut tracks: Vec<Vec<usize>> = Vec::new();
        for (i, s) in songs.iter().enumerate() {
            let artist = s.album_artist.clone().unwrap_or_else(|| s.artist.clone());
            let a = *key_to_album.entry((s.album.clone(), artist.clone())).or_insert_with(|| {
                albums.push(Album {
                    catalog_id: None,
                    library_id: Some(format!("l.{:07}", albums.len())),
                    name: s.album.clone(),
                    artist,
                    year: s.year,
                    track_count: Some(0),
                    artwork: None,
                    date_added: s.date_added.clone(),
                });
                tracks.push(Vec::new());
                albums.len() - 1
            });
            tracks[a].push(i);
        }
        for (album, t) in albums.iter_mut().zip(tracks.iter_mut()) {
            t.sort_by_key(|&i| (songs[i].disc_number.unwrap_or(1), songs[i].track_number.unwrap_or(0), i));
            album.track_count = Some(t.len() as u32);
        }
        let mut order: Vec<usize> = (0..albums.len()).collect();
        order.sort_by_cached_key(|&a| albums[a].name.to_lowercase());
        let mut sorted_albums = Vec::with_capacity(albums.len());
        let mut sorted_tracks = Vec::with_capacity(albums.len());
        for a in order {
            sorted_albums.push(std::mem::take(&mut albums[a]));
            sorted_tracks.push(std::mem::take(&mut tracks[a]));
        }
        let album_by_id = sorted_albums
            .iter()
            .enumerate()
            .filter_map(|(i, a)| a.library_id.clone().map(|id| (id, i)))
            .collect();
        let lower = |s: &str| s.chars().filter(|c| !c.is_control()).flat_map(char::to_lowercase).collect::<String>();
        let album_text = sorted_albums.iter().map(|a| (lower(&a.name), lower(&a.artist))).collect();
        let album_ids = sorted_albums.iter().filter_map(|a| a.catalog_id.clone()).collect();
        let album_keys = sorted_albums.iter().map(album_key).collect();
        let mut seen: HashSet<String> = HashSet::new();
        let artist_names = songs
            .iter()
            .map(|s| s.album_artist.as_deref().filter(|a| !a.trim().is_empty()).unwrap_or(&s.artist))
            .filter(|n| !n.trim().is_empty())
            .filter_map(|n| {
                let folded = prestissimo_library::fold(n);
                seen.insert(folded.clone()).then(|| (n.to_string(), folded))
            })
            .collect();
        FakeCatalog {
            songs,
            text,
            starts,
            albums: sorted_albums,
            album_text,
            album_tracks: sorted_tracks,
            album_by_id,
            album_ids,
            album_keys,
            artist_names,
            playlists: Vec::new(),
            playlist_tracks: Vec::new(),
        }
    }

    /// Adds a playlist of the songs at these indices (into [`FakeCatalog::all_songs`]).
    pub fn with_playlist(mut self, mut playlist: Playlist, songs: Vec<usize>) -> Self {
        if playlist.library_id.is_none() {
            playlist.library_id = Some(format!("p.{:05}", self.playlists.len()));
        }
        let songs: Vec<usize> = songs.into_iter().filter(|&i| i < self.songs.len()).collect();
        playlist.track_count = Some(songs.len() as u32);
        self.playlists.push(playlist);
        self.playlist_tracks.push(songs);
        self
    }

    /// All songs, sorted by name (the order `songs` pages through).
    pub fn all_songs(&self) -> &[Song] {
        &self.songs
    }

    /// A generated library of `n` songs in albums of 8 to 16 tracks, about one song in 23 not
    /// playable from the catalogue, and two dozen playlists. Deterministic.
    pub fn demo(n: usize) -> Self {
        const ADJ: [&str; 32] = [
            "Midnight", "Golden", "Electric", "Silver", "Broken", "Velvet", "Neon", "Quiet", "Wild",
            "Crystal", "Hollow", "Burning", "Paper", "Summer", "Winter", "Lonely", "Distant", "Fading",
            "Endless", "Secret", "Northern", "Restless", "Sacred", "Hidden", "Purple", "Electric Blue",
            "Lucky", "Little", "Glass", "Static", "Sweet", "Last",
        ];
        const NOUN: [&str; 32] = [
            "River", "Heart", "City", "Dreams", "Fire", "Sky", "Road", "Ocean", "Light", "Garden",
            "Echo", "Mirror", "Shadow", "Train", "Rain", "Stars", "Highway", "Letters", "Waves",
            "Thunder", "Morning", "Summer", "Lights", "Machine", "Kingdom", "Satellite", "Avenue",
            "Horizon", "Heartbeat", "Island", "Coastline", "Parade",
        ];
        const FIRST: [&str; 16] = [
            "Ava", "Leo", "Maya", "Noah", "Zoe", "Kai", "Iris", "Theo", "Luna", "Ezra", "Nina", "Owen",
            "Ruby", "Finn", "Cleo", "Jude",
        ];
        const LAST: [&str; 16] = [
            "Hart", "Vale", "Stone", "Reyes", "Black", "Moreau", "Quinn", "Okafor", "Lind", "Sato",
            "Novak", "Price", "Rivers", "Kaur", "Webb", "Silva",
        ];
        const GENRES: [&str; 8] = ["Pop", "Rock", "Alternative", "Electronic", "Hip-Hop", "Jazz", "Indie", "Soul"];
        const SUFFIX: [&str; 6] = ["", "", "", " (Live)", " (Acoustic)", " II"];

        let mut rng = Rng::new(0xA11CE);
        let mut songs = Vec::with_capacity(n);
        let mut album_no = 0usize;
        while songs.len() < n {
            let artist = if rng.below(3) == 0 {
                format!("The {} {}", ADJ[rng.below(ADJ.len())], NOUN[rng.below(NOUN.len())])
            } else {
                format!("{} {}", FIRST[rng.below(FIRST.len())], LAST[rng.below(LAST.len())])
            };
            let album = format!("{} {} Vol. {}", ADJ[rng.below(ADJ.len())], NOUN[rng.below(NOUN.len())], album_no % 9 + 1);
            let year = 1965 + rng.below(61) as u16;
            let genre = GENRES[rng.below(GENRES.len())];
            let tracks = 8 + rng.below(9);
            for t in 0..tracks {
                if songs.len() == n {
                    break;
                }
                let i = songs.len();
                let name = format!(
                    "{} {}{}",
                    ADJ[rng.below(ADJ.len())],
                    NOUN[rng.below(NOUN.len())],
                    SUFFIX[rng.below(SUFFIX.len())]
                );
                songs.push(Song {
                    catalog_id: (i % 23 != 22).then(|| format!("{}", 1_000_000_000u64 + i as u64)),
                    library_id: Some(format!("i.{i:08}")),
                    name,
                    artist: artist.clone(),
                    album: album.clone(),
                    album_artist: Some(artist.clone()),
                    duration_ms: 95_000 + rng.below(260_000) as u32,
                    track_number: Some(t as u32 + 1),
                    disc_number: Some(1),
                    year: Some(year),
                    genre: Some(genre.to_string()),
                    artwork: None,
                    explicit: rng.below(10) == 0,
                    date_added: None,
                });
            }
            album_no += 1;
        }
        let mut cat = FakeCatalog::new(songs);
        const PLAYLISTS: [&str; 24] = [
            "Favourites", "Workout", "Focus", "Road Trip", "Late Night", "Sunday Morning", "Dinner",
            "Throwbacks", "Chill", "Party", "Rainy Day", "Running", "Coding", "Summer 2024",
            "Summer 2025", "Summer 2026", "Acoustic", "Live Sets", "Deep Cuts", "Discovery",
            "Commute", "Sleep", "Covers", "Everything",
        ];
        let total = cat.songs.len();
        for (p, name) in PLAYLISTS.iter().enumerate() {
            if total == 0 {
                break;
            }
            let len = if *name == "Everything" { total } else { (25 + rng.below(1500)).min(total) };
            let picks: Vec<usize> = if len == total { (0..total).collect() } else { (0..len).map(|_| rng.below(total)).collect() };
            cat = cat.with_playlist(
                Playlist {
                    library_id: Some(format!("p.demo{p:03}")),
                    name: name.to_string(),
                    curator: Some("You".into()),
                    can_edit: true,
                    ..Playlist::default()
                },
                picks,
            );
        }
        cat
    }

    fn song_text(&self, i: usize) -> &str {
        &self.text[self.starts[i]..self.starts[i + 1]]
    }
}

/// What makes two albums the same one when their catalogue ids cannot tell: name and album
/// artist, folded as library search folds them.
pub fn album_key(a: &Album) -> (String, String) {
    (prestissimo_library::fold(&a.name), prestissimo_library::fold(&a.artist))
}

fn query_words(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|w| w.chars().filter(|c| !c.is_control()).flat_map(char::to_lowercase).collect::<String>())
        .filter(|w| !w.is_empty())
        .collect()
}

/// The names (with their folded forms) every folded word of `query` starts a folded word of, best
/// first: an exact name, then shorter names, then the folded name. At most `limit`.
fn by_name<'a>(names: &'a [(String, String)], query: &str, limit: usize) -> Vec<&'a str> {
    let q = prestissimo_library::fold(query);
    let terms: Vec<&str> = q.split(' ').filter(|t| !t.is_empty()).collect();
    if terms.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut hits: Vec<(bool, usize, &str, &str)> = names
        .iter()
        .filter(|(_, f)| terms.iter().all(|t| f.split(' ').any(|w| w.starts_with(t))))
        .map(|(n, f)| (*f != q, n.chars().count(), f.as_str(), n.as_str()))
        .collect();
    hits.sort_unstable();
    hits.into_iter().take(limit).map(|h| h.3).collect()
}

impl Catalog for FakeCatalog {
    fn search_local(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        let words = query_words(query);
        let Some(needle) = words.iter().max_by_key(|w| w.len()) else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        let mut from = 0;
        while out.len() < limit {
            let Some(hit) = self.text[from..].find(needle.as_str()) else { break };
            let at = from + hit;
            let i = self.starts.partition_point(|&s| s <= at) - 1;
            let text = self.song_text(i);
            if words.iter().all(|w| std::ptr::eq(w, needle) || text.contains(w.as_str())) {
                out.push(self.songs[i].clone());
            }
            from = self.starts[i + 1];
        }
        Ok(out)
    }

    /// Every word must be in the name or the artist, as a substring (like the songs here).
    fn search_albums(&self, query: &str, limit: usize) -> Result<Vec<Album>> {
        let words = query_words(query);
        if words.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // (words found in the artist only, name length, album) for every album every word hits.
        let mut hits: Vec<(usize, usize, usize)> = Vec::new();
        'albums: for (i, (name, artist)) in self.album_text.iter().enumerate() {
            let mut artist_only = 0;
            for w in &words {
                if name.contains(w.as_str()) {
                    continue;
                }
                if artist.contains(w.as_str()) {
                    artist_only += 1;
                    continue;
                }
                continue 'albums;
            }
            hits.push((artist_only, self.albums[i].name.chars().count(), i));
        }
        hits.sort_unstable();
        Ok(hits.into_iter().take(limit).map(|(_, _, i)| self.albums[i].clone()).collect())
    }

    fn owned_albums(&self, albums: &[Album]) -> Result<Vec<bool>> {
        Ok(albums
            .iter()
            .map(|a| a.catalog_id.as_deref().is_some_and(|id| self.album_ids.contains(id)) || self.album_keys.contains(&album_key(a)))
            .collect())
    }

    /// The names the songs go under (album artist, else artist), one per folded name; every
    /// word of the query must start a word of the name (folded: case and accents aside); an
    /// exact name first, then shorter names.
    fn search_artists(&self, query: &str, limit: usize) -> Result<Vec<Artist>> {
        Ok(by_name(&self.artist_names, query, limit).into_iter().map(|n| Artist { name: n.to_string(), ..Artist::default() }).collect())
    }

    fn search_playlists(&self, query: &str, limit: usize) -> Result<Vec<Playlist>> {
        let names: Vec<(String, String)> = self.playlists.iter().map(|p| (p.name.clone(), prestissimo_library::fold(&p.name))).collect();
        let hits = by_name(&names, query, limit);
        // By position, so two playlists of one name are both found.
        let mut out = Vec::with_capacity(hits.len());
        let mut used: HashSet<usize> = HashSet::new();
        for n in hits {
            if let Some(i) = (0..self.playlists.len()).find(|&i| self.playlists[i].name == n && used.insert(i)) {
                out.push(self.playlists[i].clone());
            }
        }
        Ok(out)
    }

    fn songs(&self, offset: usize, limit: usize) -> Result<Vec<Song>> {
        let start = offset.min(self.songs.len());
        let end = start.saturating_add(limit).min(self.songs.len());
        Ok(self.songs[start..end].to_vec())
    }

    fn song_count(&self) -> Result<usize> {
        Ok(self.songs.len())
    }

    fn albums(&self, offset: usize, limit: usize) -> Result<Vec<Album>> {
        let start = offset.min(self.albums.len());
        let end = start.saturating_add(limit).min(self.albums.len());
        Ok(self.albums[start..end].to_vec())
    }

    fn album_songs(&self, album: &Album) -> Result<Vec<Song>> {
        let found = album
            .library_id
            .as_ref()
            .and_then(|id| self.album_by_id.get(id).copied())
            .or_else(|| self.albums.iter().position(|a| a.name == album.name && a.artist == album.artist));
        Ok(found.map(|a| self.album_tracks[a].iter().map(|&i| self.songs[i].clone()).collect()).unwrap_or_default())
    }

    fn playlists(&self) -> Result<Vec<Playlist>> {
        Ok(self.playlists.clone())
    }

    fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>> {
        let found = self
            .playlists
            .iter()
            .position(|p| p.library_id.is_some() && p.library_id == playlist.library_id)
            .or_else(|| self.playlists.iter().position(|p| p.name == playlist.name));
        Ok(found.map(|p| self.playlist_tracks[p].iter().map(|&i| self.songs[i].clone()).collect()).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn song(name: &str, artist: &str, album: &str, track: u32) -> Song {
        Song {
            catalog_id: Some(format!("{name}-{track}")),
            name: name.into(),
            artist: artist.into(),
            album: album.into(),
            track_number: Some(track),
            ..Song::default()
        }
    }

    #[test]
    fn search_matches_every_word_case_insensitively_across_fields() {
        let c = FakeCatalog::new(vec![
            song("Help!", "The Beatles", "Help!", 1),
            song("Yesterday", "The Beatles", "Help!", 13),
            song("Helpless", "Neil Young", "Deja Vu", 3),
            song("Ünder Pressure", "Queen", "Hot Space", 11),
        ]);
        let names = |q: &str| c.search_local(q, 10).unwrap().into_iter().map(|s| s.name).collect::<Vec<_>>();
        assert_eq!(names("help"), ["Help!", "Helpless", "Yesterday"]);
        assert_eq!(names("beatles HELP"), ["Help!", "Yesterday"]);
        assert_eq!(names("neil help"), ["Helpless"]);
        assert_eq!(names("ünder"), ["Ünder Pressure"]);
        assert!(names("   ").is_empty());
        assert!(names("zzz").is_empty());
        // A field separator never lets a query match across two fields or two songs.
        assert!(names("help!the").is_empty());
        assert_eq!(c.search_local("e", 2).unwrap().len(), 2);
    }

    #[test]
    fn songs_page_by_name_and_albums_group_tracks_in_order() {
        let c = FakeCatalog::new(vec![
            song("b", "X", "Alpha", 2),
            song("a", "X", "Alpha", 1),
            song("c", "Y", "Beta", 1),
        ]);
        assert_eq!(c.song_count().unwrap(), 3);
        assert_eq!(c.songs(1, 10).unwrap().iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["b", "c"]);
        assert!(c.songs(10, 10).unwrap().is_empty());
        let albums = c.albums(0, 10).unwrap();
        assert_eq!(albums.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Alpha", "Beta"]);
        assert_eq!(albums[0].track_count, Some(2));
        let tracks = c.album_songs(&albums[0]).unwrap();
        assert_eq!(tracks.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn album_search_matches_every_word_in_the_name_or_artist_names_first() {
        let mut songs = vec![
            song("Come Together", "The Beatles", "Abbey Road", 1),
            song("Let It Be", "The Beatles", "Let It Be", 1),
            song("Dancing Queen", "ABBA", "Gold", 1),
            song("Gold", "Spandau Ballet", "True", 1),
            song("Road", "Nick Drake", "Pink Moon", 1),
            song("Dreams", "Fleetwood Mac", "Rumours", 1),
            song("Waterloo", "ABBA", "ABBA Gold Hits", 1),
        ];
        // An album artist names the album's artist, whatever the track artist.
        songs[0].album_artist = Some("The Beatles".into());
        songs[0].artist = "The Beatles feat. Nobody".into();
        let c = FakeCatalog::new(songs);
        let names = |q: &str, limit: usize| c.search_albums(q, limit).unwrap().into_iter().map(|a| a.name).collect::<Vec<_>>();
        assert_eq!(names("road", 10), ["Abbey Road"], "songs named Road are not albums");
        assert_eq!(names("beatles", 10), ["Let It Be", "Abbey Road"], "artist matches, shorter names first");
        assert_eq!(names("GOLD", 10), ["Gold", "ABBA Gold Hits"]);
        assert_eq!(names("abba gold", 10), ["ABBA Gold Hits", "Gold"], "both words in the name first");
        assert_eq!(names("abba gold", 1), ["ABBA Gold Hits"]);
        assert!(names("gold beatles", 10).is_empty(), "every word counts");
        assert!(names("  ", 10).is_empty());
        assert!(names("gold", 0).is_empty());
        let gold = &c.search_albums("gold", 1).unwrap()[0];
        assert_eq!((gold.artist.as_str(), gold.track_count), ("ABBA", Some(1)));
        assert_eq!(c.album_songs(gold).unwrap()[0].name, "Dancing Queen");

        // Over the demo library: every album is a "Vol.", so that fills the page, shortest names
        // first; every album found for two words has both in its name or artist.
        let demo = FakeCatalog::demo(5_000);
        let lens: Vec<usize> = demo.search_albums("vol", 25).unwrap().iter().map(|a| a.name.chars().count()).collect();
        assert_eq!(lens.len(), 25);
        assert!(lens.windows(2).all(|w| w[0] <= w[1]), "shorter names first: {lens:?}");
        let found = demo.search_albums("the vol", 500).unwrap();
        assert!(!found.is_empty());
        for a in found {
            let text = format!("{} {}", a.name, a.artist).to_lowercase();
            assert!(text.contains("the") && text.contains("vol"), "{a:?}");
        }
    }

    #[test]
    fn owned_albums_look_at_the_whole_library_by_id_or_folded_name_and_artist() {
        let c = FakeCatalog::new(vec![song("Come Together", "The Beatles", "Abbey Road", 1), song("Dreams", "Fleetwood Mac", "Rumours", 1)]);
        let album = |id: Option<&str>, name: &str, artist: &str| Album { catalog_id: id.map(String::from), name: name.into(), artist: artist.into(), ..Album::default() };
        let asked = [
            album(Some("am1"), "ABBEY ROAD", "the beatles"),
            album(None, "Rumours!", "Fleetwood  Mac"),
            album(Some("am3"), "Tusk", "Fleetwood Mac"),
            album(Some("am4"), "Abbey Road", "Someone Else"),
        ];
        assert_eq!(c.owned_albums(&asked).unwrap(), [true, true, false, false]);
        assert!(c.owned_albums(&[]).unwrap().is_empty());
    }

    #[test]
    fn artists_and_playlists_match_every_word_by_name_case_and_accents_aside() {
        let mut compilation = song("Ace of Spades", "Mot\u{f6}rhead", "Loud", 1);
        compilation.album_artist = Some("Various Artists".into());
        let c = FakeCatalog::new(vec![
            song("Halo", "Beyonc\u{e9}", "I Am", 1),
            song("Single Ladies", "beyonc\u{e9}", "Dangerously", 1),
            song("Hopp\u{ed}polla", "Sigur R\u{f3}s", "Takk", 1),
            song("Halo Song", "Halo Benders", "God Don't Make", 1),
            compilation,
        ])
        .with_playlist(Playlist { name: "Late Night Drive".into(), ..Playlist::default() }, vec![0])
        .with_playlist(Playlist { name: "Night".into(), ..Playlist::default() }, vec![1])
        .with_playlist(Playlist { name: "Caf\u{e9} Mornings".into(), ..Playlist::default() }, vec![]);
        let artists = |q: &str| c.search_artists(q, 10).unwrap().into_iter().map(|a| a.name).collect::<Vec<_>>();
        assert_eq!(artists("BEYONCE"), ["Beyonc\u{e9}"], "one artist however it is spelt (as first met)");
        assert_eq!(artists("ros"), ["Sigur R\u{f3}s"]);
        assert_eq!(artists("various"), ["Various Artists"]);
        assert!(artists("motorhead").is_empty(), "a compilation's song goes under its album artist");
        assert!(artists("eyonce").is_empty(), "a word starts with each term");
        assert!(artists(" ").is_empty());
        let playlists = |q: &str| c.search_playlists(q, 10).unwrap().into_iter().map(|p| p.name).collect::<Vec<_>>();
        assert_eq!(playlists("night"), ["Night", "Late Night Drive"], "an exact name first");
        assert_eq!(playlists("CAFE"), ["Caf\u{e9} Mornings"]);
        assert!(playlists("night cafe").is_empty());
        assert_eq!(c.search_playlists("night", 1).unwrap()[0].library_id.as_deref(), Some("p.00001"));
    }

    #[test]
    fn demo_library_of_50k_builds_and_searches_within_budget() {
        let t = Instant::now();
        let c = FakeCatalog::demo(50_000);
        let built = t.elapsed();
        assert_eq!(c.song_count().unwrap(), 50_000);
        assert!(c.all_songs().iter().any(|s| s.catalog_id.is_none()));
        assert!(c.playlists().unwrap().len() >= 20);
        assert!(built < Duration::from_millis(1500), "demo build took {built:?}");

        // A one-letter query that matches nearly every song, a miss that scans all, and the real
        // worst case: a common longest word with a rare second one ("the zz", "heart qqq"), where
        // every hit of the common word is checked against the rare one and the 500 cap is never
        // reached.
        let mut times = Vec::new();
        for q in ["e", "midnight river", "zzzz", "the", "golden heart vol", "the zz", "heart qqq", "vol zz"] {
            let t = Instant::now();
            let r = c.search_local(q, 500).unwrap();
            let took = t.elapsed();
            times.push((took, q));
            assert!(r.len() <= 500);
        }
        let common_hits = c.text.matches("vol").count();
        assert!(common_hits > 40_000, "\"vol\" is in nearly every song: {common_hits}");
        assert!(c.search_local("vol zz", 500).unwrap().is_empty());
        let (worst, q) = times.iter().max().unwrap();
        eprintln!("search over 50,000 songs: worst {worst:?} for {q:?}; all {times:?}");
        assert!(*worst < Duration::from_millis(12), "search over 50,000 songs took {worst:?} for {q:?}");
    }
}

/// The real catalogue: the local SQLite mirror of the user's library.
impl Catalog for prestissimo_library::Library {
    fn search_local(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        self.search(query, limit)
    }
    fn search_albums(&self, query: &str, limit: usize) -> Result<Vec<Album>> {
        prestissimo_library::Library::search_albums(self, query, limit)
    }
    fn owned_albums(&self, albums: &[Album]) -> Result<Vec<bool>> {
        prestissimo_library::Library::owned_albums(self, albums)
    }
    fn search_artists(&self, query: &str, limit: usize) -> Result<Vec<Artist>> {
        prestissimo_library::Library::search_artists(self, query, limit)
    }
    fn search_playlists(&self, query: &str, limit: usize) -> Result<Vec<Playlist>> {
        prestissimo_library::Library::search_playlists(self, query, limit)
    }
    fn songs(&self, offset: usize, limit: usize) -> Result<Vec<Song>> {
        prestissimo_library::Library::songs(self, prestissimo_library::SongSort::Name, offset, limit)
    }
    fn song_count(&self) -> Result<usize> {
        prestissimo_library::Library::song_count(self)
    }
    fn albums(&self, offset: usize, limit: usize) -> Result<Vec<Album>> {
        prestissimo_library::Library::albums(self, offset, limit)
    }
    fn album_songs(&self, album: &Album) -> Result<Vec<Song>> {
        prestissimo_library::Library::album_songs(self, album)
    }
    fn playlists(&self) -> Result<Vec<Playlist>> {
        prestissimo_library::Library::playlists(self)
    }
    fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>> {
        match playlist.library_id.as_deref() {
            Some(id) => prestissimo_library::Library::playlist_songs(self, id),
            None => Ok(Vec::new()),
        }
    }
    fn last_synced(&self) -> Option<String> {
        prestissimo_library::Library::last_synced(self).ok().flatten()
    }
}
