//! Where songs come from: the local library (SQLite, read here directly, never through the
//! player) and the Apple Music catalogue. Both sit behind small traits so the tools run under
//! tests with fakes. Neither is touched until a tool needs it: the MCP handshake never waits on
//! a database or the network.

use prestissimo_apple::{Playlist, Song};
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

/// The user's library as the tools need it.
pub trait Library: Send + Sync {
    /// Songs matching every word of `query`, best first, at most `limit`.
    fn search(&self, query: &str, limit: usize) -> Result<Vec<Song>>;
    fn playlists(&self) -> Result<Vec<Playlist>>;
    /// A playlist's songs in playlist order.
    fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>>;
}

/// The Apple Music catalogue as the tools need it.
pub trait Catalogue: Send + Sync {
    /// Catalogue songs for a search, best first, at most `limit` (1 to 25).
    fn search_songs(&self, query: &str, limit: usize) -> Result<Vec<Song>>;
    /// One catalogue song by id; None when there is no such song.
    fn song(&self, catalog_id: &str) -> Result<Option<Song>>;
    /// The most recently played tracks, newest first.
    fn recent(&self, limit: usize) -> Result<Vec<Song>>;
}

impl<T: Library + ?Sized> Library for Box<T> {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        (**self).search(query, limit)
    }
    fn playlists(&self) -> Result<Vec<Playlist>> {
        (**self).playlists()
    }
    fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>> {
        (**self).playlist_songs(playlist)
    }
}

impl<T: Catalogue + ?Sized> Catalogue for Box<T> {
    fn search_songs(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        (**self).search_songs(query, limit)
    }
    fn song(&self, catalog_id: &str) -> Result<Option<Song>> {
        (**self).song(catalog_id)
    }
    fn recent(&self, limit: usize) -> Result<Vec<Song>> {
        (**self).recent(limit)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The library database the player keeps (`%LOCALAPPDATA%\prestissimo\library.db`), read through a
/// read-only connection (`prestissimo_library::open_read_only`) opened for each call and closed when it
/// returns. prestissimo-mcp never creates, rebuilds or moves the database and never changes its contents
/// (SQLite may still create its `-wal` and `-shm` files next to it, rebuild the WAL index, and
/// leave both files behind). A library that does not exist yet reads as empty until the player
/// syncs one.
///
/// Why a connection per call rather than one kept open: on a 50,000-song library a search with
/// open and close takes 1.4 to 2.2 ms (95th percentile) against 0.3 to 0.5 ms on a kept
/// connection (the tests below and crates/library/tests/read_only.rs), so about 1 to 1.5 ms more
/// per call, and AI clients call tools seconds apart. One state costs more: after the player
/// exited uncleanly with a full WAL, and until it next runs, every call also re-reads the
/// leftover WAL to rebuild its index (about 20 to 23 ms for a full 50,000-song WAL, measured in
/// read_only.rs), since a read-only connection cannot fold the WAL into the database and the
/// next first opener starts the index afresh. A kept connection would hold the database
/// and its WAL files open for as long as prestissimo-mcp runs (hours): on Windows the player then cannot
/// move a damaged library aside, so it fails to start, and the user cannot delete the file; and
/// a newer player's rebuild of the tables would go unseen until a query failed. Opened per call,
/// nothing is held between calls, every call checks the schema version inside its own snapshot
/// ([`prestissimo_library::Library::read_checked`]), and tool calls running at the same time do not wait
/// for each other.
pub struct LocalLibrary {
    path: PathBuf,
}

impl LocalLibrary {
    pub fn new(path: PathBuf) -> Self {
        LocalLibrary { path }
    }

    fn with<T: Default>(&self, f: impl FnOnce(&prestissimo_library::Library) -> Result<T>) -> Result<T> {
        if !self.path.is_file() {
            // Not synced yet: nothing to read, and nothing to create here.
            return Ok(T::default());
        }
        // Closed when this returns, an error included.
        prestissimo_library::open_read_only(&self.path)?.read_checked(f)
    }
}

impl Library for LocalLibrary {
    fn search(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        self.with(|db| db.search(query, limit))
    }
    fn playlists(&self) -> Result<Vec<Playlist>> {
        self.with(|db| db.playlists())
    }
    fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>> {
        let Some(id) = playlist.library_id.as_deref().or(playlist.catalog_id.as_deref()) else { return Ok(Vec::new()) };
        self.with(|db| db.playlist_songs(id))
    }
}

/// The Apple Music catalogue through [`prestissimo_apple::Client`], created on the first catalogue tool
/// (it needs the network) and kept. The user token stays inside the client: nothing here prints
/// or returns it.
#[derive(Default)]
pub struct AppleCatalogue {
    client: Mutex<Option<prestissimo_apple::Client>>,
}

impl AppleCatalogue {
    fn client(&self) -> Result<prestissimo_apple::Client> {
        let mut c = lock(&self.client);
        if let Some(client) = c.as_ref() {
            return Ok(client.clone());
        }
        let client = prestissimo_apple::Client::new().context("connecting to Apple Music")?;
        *c = Some(client.clone());
        Ok(client)
    }

    /// A refused sign-in (or none at all): forgets the client, opens Apple's sign-in window on the
    /// PC (`prestissimo signin --background`, quiet for a while after the user closed one) and says
    /// so in words the AI client can pass on. Other failures pass through.
    fn signed_in<T>(&self, result: Result<T>) -> Result<T> {
        let Err(e) = result else { return result };
        let text = format!("{e:#}");
        if prestissimo_apple::has_user_token() && !text.contains("HTTP 401") && !text.contains("HTTP 403") {
            return Err(e);
        }
        *lock(&self.client) = None;
        if let Ok(player) = crate::player::player_path() {
            let _ = crate::player::spawn_detached(&player, &["signin", "--background"], None);
        }
        anyhow::bail!(
            "Apple Music needs the user to sign in again: Apple's sign-in window is opening on their PC. \
             Ask them to sign in there, then try again."
        )
    }
}

impl Catalogue for AppleCatalogue {
    fn search_songs(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        let limit = limit.clamp(1, 25) as u32;
        self.signed_in(self.client().and_then(|c| Ok(c.search(query, limit)?.songs)))
    }

    fn song(&self, catalog_id: &str) -> Result<Option<Song>> {
        self.signed_in(self.song_unguarded(catalog_id))
    }

    fn recent(&self, limit: usize) -> Result<Vec<Song>> {
        self.signed_in(self.client().and_then(|c| c.recent_tracks(limit as u32)))
    }
}

impl AppleCatalogue {
    fn song_unguarded(&self, catalog_id: &str) -> Result<Option<Song>> {
        let client = self.client()?;
        // `ids=` answers an unknown id with an empty list (a path lookup would be a 404), and the
        // id travels as a query value, never as part of the path.
        let v = client.api_get(&format!("/v1/catalog/{}/songs", client.storefront), &[("ids", catalog_id)])?;
        Ok(song_from_resource(&v["data"][0]))
    }
}

/// A catalogue song resource (`{"id", "attributes": {...}}`); None when it is not one.
pub fn song_from_resource(v: &serde_json::Value) -> Option<Song> {
    let id = v["id"].as_str()?;
    let a = &v["attributes"];
    Some(Song {
        catalog_id: Some(a["playParams"]["id"].as_str().unwrap_or(id).to_string()),
        name: a["name"].as_str().unwrap_or_default().to_string(),
        artist: a["artistName"].as_str().unwrap_or_default().to_string(),
        album: a["albumName"].as_str().unwrap_or_default().to_string(),
        duration_ms: a["durationInMillis"].as_u64().unwrap_or(0).min(u32::MAX as u64) as u32,
        ..Song::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalogue_song_resource_becomes_a_song() {
        let v = serde_json::json!({
            "id": "1440806041",
            "type": "songs",
            "attributes": {"name": "Bohemian Rhapsody", "artistName": "Queen", "albumName": "A Night at the Opera",
                           "durationInMillis": 354_947, "playParams": {"id": "1440806041", "kind": "song"}}
        });
        let s = song_from_resource(&v).unwrap();
        assert_eq!(s.catalog_id.as_deref(), Some("1440806041"));
        assert_eq!((s.name.as_str(), s.artist.as_str(), s.album.as_str(), s.duration_ms), ("Bohemian Rhapsody", "Queen", "A Night at the Opera", 354_947));
        assert!(song_from_resource(&serde_json::Value::Null).is_none(), "an empty `data` list is no song");
    }

    #[test]
    fn a_missing_library_reads_as_empty_and_is_never_created() {
        let dir = std::env::temp_dir().join(format!("prestissimo-mcp-lib-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lib = LocalLibrary::new(dir.join("library.db"));
        assert!(lib.search("anything", 10).unwrap().is_empty());
        assert!(lib.playlists().unwrap().is_empty());
        assert!(lib.playlist_songs(&Playlist { name: "x".into(), library_id: Some("p.1".into()), ..Default::default() }).unwrap().is_empty());
        assert!(!dir.exists(), "neither the database nor its folder is created");
        drop(lib);
    }

    /// What the player syncs from: `songs`, and one playlist ("Everything") holding the first
    /// `playlist` of them.
    struct Synced {
        songs: Vec<Song>,
        playlist: usize,
    }

    impl prestissimo_library::LibrarySource for Synced {
        fn songs(&self, _progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<Vec<Song>> {
            Ok(self.songs.clone())
        }
        fn albums(&self) -> Result<Vec<prestissimo_library::Album>> {
            Ok(Vec::new())
        }
        fn playlists(&self) -> Result<Vec<Playlist>> {
            Ok(vec![Playlist { name: "Everything".into(), library_id: Some("p.1".into()), ..Default::default() }])
        }
        fn playlist_tracks(&self, _playlist: &Playlist) -> Result<Vec<Song>> {
            Ok(self.songs[..self.playlist].to_vec())
        }
    }

    /// splitmix64: deterministic, well spread.
    fn mix(i: u64) -> u64 {
        let mut z = i.wrapping_add(0x9E37_79B9_7F4A_7C15).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A made-up word for `k`, one of about 2,000, so that names spread over a vocabulary the way
    /// real titles do (a name shared by every song would make every query rank the whole library).
    fn word(k: u64) -> String {
        const ON: [&str; 18] = ["b", "c", "d", "f", "g", "h", "j", "k", "l", "m", "n", "p", "r", "s", "t", "v", "w", "z"];
        const VO: [&str; 10] = ["a", "e", "i", "o", "u", "ai", "ea", "ou", "oo", "y"];
        const CO: [&str; 11] = ["", "n", "r", "s", "l", "m", "x", "nd", "st", "ck", "ng"];
        format!("{}{}{}", ON[(k % 18) as usize], VO[(k / 18 % 10) as usize], CO[(k / 180 % 11) as usize])
    }

    /// Song `i`: two made-up words for the title, artist and album; a small library is
    /// "Song 0", "Song 1", ... instead.
    fn made_up_song(i: usize, small: bool) -> Song {
        let h = mix(i as u64);
        let (name, artist, album) = if small {
            (format!("Song {i}"), "Artist".to_string(), "Album".to_string())
        } else {
            (
                format!("{} {}", word(h), word(h >> 16)),
                format!("{} {}", word(h >> 32 & 0xFFF), word(h >> 44 & 0xF)),
                format!("{} {}", word(h >> 48), word(i as u64 / 13)),
            )
        };
        Song {
            catalog_id: Some(format!("{}", 1_500_000_000 + i)),
            library_id: Some(format!("i.{i:08X}")),
            name,
            artist,
            album,
            duration_ms: 200_000,
            ..Song::default()
        }
    }

    /// Syncs a library of `songs` songs into `path` the way the player does, and closes it.
    fn player_synced(path: &std::path::Path, songs: usize, playlist: usize) {
        let songs = (0..songs).map(|i| made_up_song(i, songs < 100)).collect();
        let mut lib = prestissimo_library::open(path).unwrap();
        lib.sync(&Synced { songs, playlist }, &mut |_| {}).unwrap();
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("prestissimo-mcp-lib-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn everything() -> Playlist {
        Playlist { name: "Everything".into(), library_id: Some("p.1".into()), ..Default::default() }
    }

    #[test]
    fn between_calls_no_file_of_the_library_is_held_open() {
        let dir = temp("held");
        let path = dir.join("library.db");
        player_synced(&path, 3, 2);
        let lib = LocalLibrary::new(path.clone());
        assert_eq!(lib.search("song", 10).unwrap().len(), 3);
        // On Windows an open SQLite file can be neither renamed nor deleted: the player moving a
        // damaged library aside needs both.
        let aside = dir.join("library.db.bad");
        std::fs::rename(&path, &aside).expect("library.db is not held open between calls");
        std::fs::rename(&aside, &path).unwrap();
        assert_eq!(lib.playlists().unwrap().len(), 1);
        assert_eq!(lib.playlist_songs(&everything()).unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).expect("no file in the folder is held open");
        assert!(lib.search("song", 10).unwrap().is_empty(), "a library that is gone reads as empty");
        assert!(!dir.exists(), "and is not created again");
    }

    /// `PRAGMA user_version`, read from or written into the header of a closed database (bytes
    /// 60 to 63, big endian), as a player of another version leaves it.
    fn header_version(path: &std::path::Path) -> u32 {
        let bytes = std::fs::read(path).unwrap();
        u32::from_be_bytes(bytes[60..64].try_into().unwrap())
    }

    fn set_header_version(path: &std::path::Path, version: u32) {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[60..64].copy_from_slice(&version.to_be_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_schema_version_change_is_seen_by_the_next_call_and_so_is_the_rebuild() {
        let dir = temp("version");
        let path = dir.join("library.db");
        player_synced(&path, 3, 2);
        let lib = LocalLibrary::new(path.clone());
        assert_eq!(lib.search("song", 10).unwrap().len(), 3);
        // A newer player changed the schema since the last call.
        let ours = header_version(&path);
        set_header_version(&path, ours + 1);
        let err = lib.search("song", 10).unwrap_err();
        assert!(format!("{err:#}").contains(&format!("schema version {}", ours + 1)), "{err:#}");
        assert!(lib.playlists().is_err());
        assert_eq!(header_version(&path), ours + 1, "prestissimo-mcp rebuilt nothing");
        // A player of this version rebuilt it: the next call reads it, nothing stale was kept.
        set_header_version(&path, ours);
        assert_eq!(lib.search("song", 10).unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn calls_on_a_50k_song_library_stay_within_budget() {
        let _budget = crate::budget_lock();
        // Largest plausible library: 50,000 songs and a 5,000-song playlist, each call opening
        // and closing its own connection.
        let dir = temp("big");
        let path = dir.join("library.db");
        player_synced(&path, 50_000, 5_000);
        // What a user asks for: a word of a song's title, often with the start of another.
        let queries: Vec<String> = (0..200u64)
            .map(|q| {
                let s = made_up_song((mix(q + 7) % 50_000) as usize, false);
                let mut words = s.name.split(' ');
                let first = words.next().unwrap_or_default();
                match (q % 3, words.next()) {
                    (0, Some(second)) => format!("{first} {}", &second[..second.len().min(2)]),
                    (1, _) => first.to_string(),
                    _ => format!("{first} {}", &s.artist[..s.artist.len().min(3)]),
                }
            })
            .collect();
        let p95 = |mut times: Vec<std::time::Duration>| {
            times.sort();
            times[times.len() * 95 / 100]
        };
        let timed = |f: &dyn Fn(&str)| {
            p95(queries
                .iter()
                .map(|q| {
                    let t = std::time::Instant::now();
                    f(q);
                    t.elapsed()
                })
                .collect())
        };
        let lib = LocalLibrary::new(path.clone());
        let per_call = timed(&|q: &str| assert!(!lib.search(q, 25).unwrap().is_empty(), "{q}"));
        // The same searches on one kept connection: the difference is the open and close.
        let kept = prestissimo_library::open_read_only(&path).unwrap();
        let on_kept = timed(&|q: &str| drop(kept.read_checked(|l| l.search(q, 25)).unwrap()));
        drop(kept);
        // The 5,000-song playlist, 40 times per call and 40 times on the kept connection.
        let playlist = p95((0..40)
            .map(|_| {
                let t = std::time::Instant::now();
                assert_eq!(lib.playlist_songs(&everything()).unwrap().len(), 5_000);
                t.elapsed()
            })
            .collect());
        let kept = prestissimo_library::open_read_only(&path).unwrap();
        let playlist_kept = p95((0..40)
            .map(|_| {
                let t = std::time::Instant::now();
                assert_eq!(kept.read_checked(|l| l.playlist_songs("p.1")).unwrap().len(), 5_000);
                t.elapsed()
            })
            .collect());
        drop(kept);
        eprintln!(
            "search p95 {per_call:?} per call, {on_kept:?} on a kept connection; \
             5,000-song playlist p95 {playlist:?} per call, {playlist_kept:?} kept"
        );
        // The code itself, on a kept connection: the read-write suite's budgets
        // (crates/library/tests/library.rs: search p95 5 ms, playlist 10 ms).
        let ms = std::time::Duration::from_millis;
        assert!(on_kept < ms(5), "search p95 on a kept connection {on_kept:?}");
        assert!(playlist_kept < ms(10), "playlist p95 on a kept connection {playlist_kept:?}");
        // Per call, the open and close are file-system work that Windows Defender scans and a
        // busy PC (a game running) slows: measured 2 to 25 ms. An MCP call already costs the AI
        // client's round trip (hundreds of ms), so the product budget is 50 ms per call.
        assert!(per_call < ms(50), "search p95 per call {per_call:?}");
        assert!(playlist < ms(50), "playlist p95 per call {playlist:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
