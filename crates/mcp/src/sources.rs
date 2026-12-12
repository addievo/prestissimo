//! Where songs come from: the local library (SQLite, read here directly, never through the
//! player) and the Apple Music catalogue. Both sit behind small traits so the tools run under
//! tests with fakes. Neither is touched until a tool needs it: the MCP handshake never waits on
//! a database or the network.

use am_apple::{Playlist, Song};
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

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The library database the player keeps (`%LOCALAPPDATA%\amtui\library.db`), opened read-only
/// on first use (`am_library::open_read_only`): am-mcp never creates, rebuilds or moves it. A
/// library that does not exist yet reads as empty until the player syncs one.
pub struct LocalLibrary {
    path: PathBuf,
    db: Mutex<Option<am_library::Library>>,
}

impl LocalLibrary {
    pub fn new(path: PathBuf) -> Self {
        LocalLibrary { path, db: Mutex::new(None) }
    }

    fn with<T: Default>(&self, f: impl FnOnce(&am_library::Library) -> Result<T>) -> Result<T> {
        let mut db = lock(&self.db);
        if db.is_none() {
            if !self.path.is_file() {
                // Not synced yet: nothing to read, and nothing to create here.
                return Ok(T::default());
            }
            *db = Some(am_library::open_read_only(&self.path)?);
        }
        f(db.as_ref().expect("opened above"))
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

/// The Apple Music catalogue through [`am_apple::Client`], created on the first catalogue tool
/// (it needs the network) and kept. The user token stays inside the client: nothing here prints
/// or returns it.
#[derive(Default)]
pub struct AppleCatalogue {
    client: Mutex<Option<am_apple::Client>>,
}

impl AppleCatalogue {
    fn client(&self) -> Result<am_apple::Client> {
        let mut c = lock(&self.client);
        if let Some(client) = c.as_ref() {
            return Ok(client.clone());
        }
        let client = am_apple::Client::new().context("connecting to Apple Music")?;
        *c = Some(client.clone());
        Ok(client)
    }
}

impl Catalogue for AppleCatalogue {
    fn search_songs(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        let limit = limit.clamp(1, 25) as u32;
        Ok(self.client()?.search(query, limit)?.songs)
    }

    fn song(&self, catalog_id: &str) -> Result<Option<Song>> {
        let client = self.client()?;
        // `ids=` answers an unknown id with an empty list (a path lookup would be a 404), and the
        // id travels as a query value, never as part of the path.
        let v = client.api_get(&format!("/v1/catalog/{}/songs", client.storefront), &[("ids", catalog_id)])?;
        Ok(song_from_resource(&v["data"][0]))
    }

    fn recent(&self, limit: usize) -> Result<Vec<Song>> {
        self.client()?.recent_tracks(limit as u32)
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
        let dir = std::env::temp_dir().join(format!("am-mcp-lib-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lib = LocalLibrary::new(dir.join("library.db"));
        assert!(lib.search("anything", 10).unwrap().is_empty());
        assert!(lib.playlists().unwrap().is_empty());
        assert!(lib.playlist_songs(&Playlist { name: "x".into(), library_id: Some("p.1".into()), ..Default::default() }).unwrap().is_empty());
        assert!(!dir.exists(), "neither the database nor its folder is created");
        drop(lib);
    }

    #[test]
    fn an_existing_library_opens_lazily_and_searches() {
        let dir = std::env::temp_dir().join(format!("am-mcp-lib-test-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("library.db");
        // The player made it (an empty, current library).
        drop(am_library::open(&path).unwrap());
        let lib = LocalLibrary::new(path);
        assert!(lib.db.lock().unwrap().is_none(), "nothing is opened until a tool asks");
        assert!(lib.search("anything", 10).unwrap().is_empty());
        assert!(lib.db.lock().unwrap().is_some(), "opened by the first search, and kept");
        assert!(lib.playlists().unwrap().is_empty());
        drop(lib);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
