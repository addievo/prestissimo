//! The local mirror of the user's Apple Music library (SQLite with FTS5): instant browse and
//! search without the network, synced from Apple in the background.
//!
//! One [`Library`] wraps one SQLite connection. The database runs in WAL mode, so a UI thread
//! can keep reading through its own `Library` while a background thread syncs through another:
//! the previous contents stay visible until the sync commits.
//!
//! Search is FTS5 over folded text (lowercase, no diacritics, apostrophes joined, with the part
//! after an apostrophe indexed too), every term a prefix, all terms required. Ranking: each term
//! scores the best column it hit (name 0, artist 1, album 2), lower totals first, then shorter
//! names, then the name itself.

/// Song columns in the order [`row_to_song`] reads them, as a literal for `concat!`.
macro_rules! song_columns {
    () => {
        "catalog_id, library_id, name, artist, album, album_artist, duration_ms, track_number, \
         disc_number, year, genre, artwork, explicit, date_added"
    };
}

/// The same, qualified with the `s.` alias for joins.
macro_rules! song_columns_s {
    () => {
        "s.catalog_id, s.library_id, s.name, s.artist, s.album, s.album_artist, s.duration_ms, \
         s.track_number, s.disc_number, s.year, s.genre, s.artwork, s.explicit, s.date_added"
    };
}

mod album_search;
mod apple_source;
mod codec;
mod fold;
mod name_search;
mod rank;
mod schema;
mod search;
mod sync;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};

pub use prestissimo_apple::{Album, Artist, Playlist, Song};
pub use fold::fold;

/// What a sync reads from. Implemented for `prestissimo_apple::Client` by the app; tests use fakes.
pub trait LibrarySource: Sync {
    /// Every song in the library. Calls `progress(fetched_so_far, total_if_known)` as pages
    /// arrive.
    fn songs(&self, progress: &mut dyn FnMut(usize, Option<usize>)) -> Result<Vec<Song>>;
    fn albums(&self) -> Result<Vec<Album>>;
    fn playlists(&self) -> Result<Vec<Playlist>>;
    /// The tracks of one playlist in playlist order, duplicates included.
    fn playlist_tracks(&self, playlist: &Playlist) -> Result<Vec<Song>>;
}

/// Browse orders for [`Library::songs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SongSort {
    /// By title, then artist, then album.
    #[default]
    Name,
    /// By artist, then album, then disc and track.
    Artist,
    /// By album, then album artist, then disc and track.
    Album,
    /// Newest first; songs without a date last.
    DateAdded,
}

/// A sync progress report. `stage` is one of `"songs"`, `"albums"`, `"playlists"`,
/// `"playlist tracks"`, `"saving"` and `"done"`, in that order; `total` is None while unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncProgress {
    pub stage: &'static str,
    pub done: usize,
    pub total: Option<usize>,
}

/// What a sync stored and how long it took end to end (fetching included).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub songs: usize,
    pub albums: usize,
    pub playlists: usize,
    pub millis: u64,
}

/// The library database. Every read is a single indexed query (the layout is described in
/// `schema.rs`).
pub struct Library {
    conn: Connection,
    /// The albums as album search reads them, built on its first use (see `album_search.rs`).
    album_index: std::cell::RefCell<Option<album_search::AlbumIndex>>,
    /// The artists' and playlists' names as artist and playlist search read them (see
    /// `name_search.rs`), built on their first use.
    name_index: std::cell::RefCell<Option<name_search::NameIndex>>,
}

impl std::fmt::Debug for Library {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Library").field("path", &self.conn.path()).finish()
    }
}

/// Opens (creating if needed) the library at `path`. See [`Library::open`].
pub fn open(path: &Path) -> Result<Library> {
    Library::open(path)
}

/// Opens an existing library for reading only. See [`Library::open_read_only`].
pub fn open_read_only(path: &Path) -> Result<Library> {
    Library::open_read_only(path)
}

/// An empty library that lives in memory, for tests and previews.
pub fn open_in_memory() -> Result<Library> {
    Library::open_in_memory()
}

/// `%LOCALAPPDATA%\prestissimo\library.db` (on other systems the XDG data directory).
pub fn default_path() -> PathBuf {
    Library::default_path()
}

impl Library {
    /// Opens (creating if needed) the library at `path`. Cheap on an existing database: no table
    /// is read until a query asks for it. A database written by a different schema version is
    /// emptied and rebuilt, and a file SQLite reports as not a database or as malformed (a
    /// partial copy, a disk-full write, a stray file) is moved aside to `<name>.bad` and replaced
    /// by an empty library. The library is a cache of Apple's data: the next sync fills it again.
    ///
    /// After an unclean exit during or right after a sync, this open replays the leftover WAL,
    /// which costs tens of milliseconds for a large library; call it off the UI thread if that
    /// matters.
    pub fn open(path: &Path) -> Result<Library> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating {}", dir.display()))?;
        }
        match Self::open_file(path) {
            Err(e) if is_damaged(&e) => {
                set_aside(path).with_context(|| {
                    format!("moving aside the damaged library at {} ({e:#})", path.display())
                })?;
                Self::open_file(path)
            }
            opened => opened,
        }
    }

    /// Opens an existing library for reading only, for another process sharing the player's
    /// database (prestissimo-mcp). Unlike [`Library::open`] it never creates the database, never rebuilds
    /// a schema of another version and never moves a damaged file aside: each of those is an
    /// error here, and the contents of the database file are never changed. Reads see the
    /// player's last committed sync (WAL).
    ///
    /// It is still a connection to a WAL database, with what SQLite does for every connection:
    /// it creates `<name>-wal` and `<name>-shm` when they are missing, and it may rebuild the
    /// WAL index after an unclean exit (holding the WAL write lock meanwhile, so a sync waits
    /// that long). Closing last, it leaves both files behind: an empty WAL stays empty (the
    /// player's next clean close removes them), and a WAL with frames in it stays whole, since
    /// this connection cannot copy them into the database (so, until the player next runs, every
    /// open that finds no other connection rebuilds the index from it again: about 20 ms for a
    /// full 50,000-song WAL, tests/read_only.rs). On Windows, while it is open, the
    /// database and those files cannot be renamed or deleted, so [`Library::open`] cannot move
    /// a damaged file aside meanwhile: do not keep it open longer than needed. A read in
    /// progress holds the player's post-sync checkpoint back, a bounded time (`sync.rs`); an
    /// open connection between reads holds nothing back. A connection used for more than one
    /// read should read through [`Library::read_checked`].
    pub fn open_read_only(path: &Path) -> Result<Library> {
        use rusqlite::OpenFlags;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .with_context(|| format!("opening the library at {} for reading", path.display()))?;
        schema::configure_read_only(&conn)
            .with_context(|| format!("reading the library at {}", path.display()))?;
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .with_context(|| format!("reading the library at {}", path.display()))?;
        if version != schema::VERSION {
            anyhow::bail!(
                "the library at {} has schema version {version}, this build reads version {}; \
                 open the prestissimo player once to rebuild it",
                path.display(),
                schema::VERSION
            );
        }
        rank::register(&conn)?;
        Ok(Library { conn, album_index: Default::default(), name_index: Default::default() })
    }

    /// Runs `f` on one consistent snapshot of the database, after checking inside that snapshot
    /// that the file still has the schema version this build reads: on another version `f` does
    /// not run and the error says so. For a read-only connection used again after its open: the
    /// player (a newer build, say) may have rebuilt the tables since, and a check made outside
    /// the snapshot could pass just before a rebuild. The check costs microseconds.
    ///
    /// `f` must only read and must not call this again (it runs inside a read transaction). The
    /// snapshot holds the player's post-sync checkpoint back while `f` runs, so keep `f` short.
    /// After an error the caller should let the connection go rather than trust it again.
    pub fn read_checked<T>(&self, f: impl FnOnce(&Library) -> Result<T>) -> Result<T> {
        // Deferred: the snapshot starts at the version read below and lasts until the end.
        self.conn.execute_batch("BEGIN").context("starting a library read")?;
        let result = self.current_version().and_then(|version| {
            if version != schema::VERSION {
                let path = self.conn.path().unwrap_or("the library");
                anyhow::bail!(
                    "the library at {path} now has schema version {version}, this build reads \
                     version {}; open the prestissimo player once to rebuild it",
                    schema::VERSION
                );
            }
            f(self)
        });
        // Nothing to commit on a read: this only ends the snapshot (an error may have ended it
        // already). A snapshot that could not be ended would hold checkpoints back: an error.
        if !self.conn.is_autocommit() {
            let ended = self.conn.execute_batch("ROLLBACK").context("ending a library read");
            if let (Ok(_), Err(e)) = (&result, ended) {
                return Err(e);
            }
        }
        result
    }

    /// `PRAGMA user_version` as stored in the file now.
    fn current_version(&self) -> Result<i64> {
        Ok(self.conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    fn open_file(path: &Path) -> Result<Library> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening the library at {}", path.display()))?;
        Self::init(conn)
    }

    /// An empty library that lives in memory, for tests and previews.
    pub fn open_in_memory() -> Result<Library> {
        Self::init(Connection::open_in_memory()?)
    }

    /// `%LOCALAPPDATA%\prestissimo\library.db` (on other systems the XDG data directory).
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
            })
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("prestissimo").join("library.db")
    }

    fn init(mut conn: Connection) -> Result<Library> {
        schema::configure(&conn)?;
        schema::ensure(&mut conn)?;
        rank::register(&conn)?;
        Ok(Library { conn, album_index: Default::default(), name_index: Default::default() })
    }

    /// Replaces the whole library with what `source` returns. Everything is fetched first, then
    /// written in one transaction: on any error nothing changes, and other connections keep
    /// reading the previous contents until the commit.
    pub fn sync(
        &mut self,
        source: &dyn LibrarySource,
        progress: &mut dyn FnMut(SyncProgress),
    ) -> Result<SyncStats> {
        let stats = sync::sync(&mut self.conn, source, progress);
        // This connection's own commits leave its `data_version` as it was: the album index
        // cannot notice them, so it is dropped here (rebuilt by the next album search).
        *self.album_index.get_mut() = None;
        *self.name_index.get_mut() = None;
        stats
    }

    /// Up to `limit` songs matching every whitespace-separated term of `query` as a prefix of a
    /// word in the name, artist or album (case and diacritic insensitive). Best matches first:
    /// name hits above artist hits above album hits, then shorter names. An empty query (or one
    /// with no letters or digits) returns nothing, and so does one with more than 32 distinct
    /// terms (rather than ignore some of them).
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
        search::search(&self.conn, query, limit)
    }

    /// Up to `limit` library albums whose title or album artist matches every whitespace-
    /// separated term of `query` as a prefix of a word, with the folding of [`Library::search`]
    /// (a term may hit the title and another the artist). Best matches first: albums whose terms
    /// all hit the title, then fewer artist-only terms, then shorter titles. An empty query (or
    /// one with no letters or digits), and one with more than 32 distinct terms, return nothing.
    ///
    /// The first album search after opening or after a sync reads every album once (a few
    /// milliseconds for thousands of albums); later ones only scan memory.
    pub fn search_albums(&self, query: &str, limit: usize) -> Result<Vec<Album>> {
        album_search::search(&self.conn, &self.album_index, query, limit)
    }

    /// For each of `albums` (Apple Music's, say), whether the library already holds it: an album
    /// with the same catalogue id, or with the same title and album artist once folded as search
    /// folds them. Reads the album search's in-memory index (built here if need be), so asking
    /// about a page of albums only looks them up in memory.
    pub fn owned_albums(&self, albums: &[Album]) -> Result<Vec<bool>> {
        album_search::owned(&self.conn, &self.album_index, albums)
    }

    /// Up to `limit` library artists whose name matches every whitespace-separated term of
    /// `query` as a prefix of a word, with the folding of [`Library::search`]: the names the
    /// library's songs and albums go under (a song's album artist, else its artist; an album's
    /// artist), one per folded name. An exact name first, then shorter names. The artists carry
    /// only their name (the mirror holds no artist ids). An empty query, or one with more than
    /// 32 distinct terms, returns nothing.
    pub fn search_artists(&self, query: &str, limit: usize) -> Result<Vec<Artist>> {
        name_search::artists(&self.conn, &self.name_index, query, limit)
    }

    /// Up to `limit` library playlists whose name matches every term of `query`, as
    /// [`Library::search_artists`] matches artists.
    pub fn search_playlists(&self, query: &str, limit: usize) -> Result<Vec<Playlist>> {
        name_search::playlists(&self.conn, &self.name_index, query, limit)
    }

    /// One page of the library in the given order.
    pub fn songs(&self, sort: SongSort, offset: usize, limit: usize) -> Result<Vec<Song>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sort = match sort {
            SongSort::Name => schema::SORT_NAME,
            SongSort::Artist => schema::SORT_ARTIST,
            SongSort::Album => schema::SORT_ALBUM,
            SongSort::DateAdded => schema::SORT_DATE_ADDED,
        };
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ",
            song_columns_s!(),
            " FROM song_order AS o CROSS JOIN songs AS s ON s.id = o.song_id \
             WHERE o.sort = ?1 AND o.pos >= ?2 ORDER BY o.pos LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![sort, to_i64(offset), to_i64(limit)], row_to_song)?;
        collect(rows, limit)
    }

    /// Number of songs in the library.
    pub fn song_count(&self) -> Result<usize> {
        let mut stmt =
            self.conn.prepare_cached("SELECT value FROM meta WHERE key = 'song_count'")?;
        let n: Option<i64> = stmt.query_row([], |r| r.get(0)).optional()?;
        Ok(n.unwrap_or(0).max(0) as usize)
    }

    /// One page of albums, ordered by artist, then year (unknown last), then name.
    pub fn albums(&self, offset: usize, limit: usize) -> Result<Vec<Album>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT catalog_id, library_id, name, artist, year, track_count, artwork, date_added \
             FROM albums WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![to_i64(offset), to_i64(limit)], row_to_album)?;
        collect(rows, limit)
    }

    /// The library songs of `album`, in disc then track order.
    ///
    /// Songs are tied to library albums at sync time (by title and album artist, then title and
    /// track artist, then title with tie-breakers; see `sync.rs`), and a library album (found by
    /// its library id, else its catalogue id) lists exactly the songs tied to it, nothing when
    /// none are. Any other album (a catalogue album) is first matched to a library album with the
    /// same title and artist (the year picks between same-named ones); failing that, it lists the
    /// songs no library album claimed that are filed under its title and artist, or under its
    /// title by an artist sharing words with its own ("Queen & David Bowie" for "Queen").
    pub fn album_songs(&self, album: &Album) -> Result<Vec<Song>> {
        if let Some(id) = self.library_album_id(album)? {
            return self.linked_songs(id);
        }
        let mut key = String::with_capacity(album.name.len() + album.artist.len() + 1);
        sync::album_key(&album.name, &album.artist, &mut key);
        let sep = key.find(sync::ALBUM_KEY_SEPARATOR).unwrap_or(key.len());
        if sep == 0 {
            return Ok(Vec::new());
        }
        if let Some(id) = self.album_by_key(&key, album.year)? {
            return self.linked_songs(id);
        }

        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ",
            song_columns!(),
            " FROM songs WHERE album_key = ?1 \
             ORDER BY coalesce(disc_number, 1), coalesce(track_number, 4294967296), id"
        ))?;
        let songs = collect(stmt.query_map([&key], row_to_song)?, 32)?;
        if !songs.is_empty() || sep + 1 == key.len() {
            return Ok(songs);
        }

        // Same title, any artist: keys are "<title>\u{1f}<artist>", and \u{20} is the next code
        // point after \u{1f}. Kept only when the artists share words.
        let artist = &key[sep + 1..];
        let lo = &key[..=sep];
        let mut hi = String::with_capacity(sep + 1);
        hi.push_str(&key[..sep]);
        hi.push(' ');
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ",
            song_columns!(),
            ", album_key FROM songs WHERE album_key >= ?1 AND album_key < ?2 \
             ORDER BY album_key, coalesce(disc_number, 1), coalesce(track_number, 4294967296), id"
        ))?;
        let shared =
            |other: &str| fold::contains_words(other, artist) || fold::contains_words(artist, other);
        let mut rows = stmt.query(params![lo, hi])?;
        let mut out = Vec::new();
        let mut folded = String::new();
        while let Some(row) = rows.next()? {
            let filed_artist = row.get_ref(14)?.as_str()?.get(sep + 1..).unwrap_or("");
            folded.clear();
            fold::fold_into(row.get_ref(3)?.as_str()?, &mut folded);
            if shared(filed_artist) || shared(&folded) {
                out.push(row_to_song(row)?);
            }
        }
        Ok(out)
    }

    /// The row id of the library album `album` is, by library id, else by catalogue id.
    fn library_album_id(&self, album: &Album) -> Result<Option<i64>> {
        const BY_LIBRARY_ID: &str = "SELECT id FROM albums WHERE library_id = ?1 ORDER BY id LIMIT 1";
        const BY_CATALOG_ID: &str = "SELECT id FROM albums WHERE catalog_id = ?1 ORDER BY id LIMIT 1";
        for (sql, id) in [(BY_LIBRARY_ID, &album.library_id), (BY_CATALOG_ID, &album.catalog_id)] {
            let Some(id) = id else { continue };
            let found = self.conn.prepare_cached(sql)?.query_row([id], |r| r.get(0)).optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// The row id of the one library album filed under `key`; with several (same title and
    /// artist), the one from `year`. None when that does not pick exactly one.
    fn album_by_key(&self, key: &str, year: Option<u16>) -> Result<Option<i64>> {
        let mut stmt =
            self.conn.prepare_cached("SELECT id, year FROM albums WHERE key = ?1 ORDER BY id")?;
        let mut rows = stmt.query([key])?;
        let (mut first, mut count) = (None, 0usize);
        let (mut same_year, mut same_year_count) = (None, 0usize);
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            count += 1;
            first.get_or_insert(id);
            if year.is_some() && row.get::<_, Option<u16>>(1)? == year {
                same_year_count += 1;
                same_year.get_or_insert(id);
            }
        }
        Ok(match (count, same_year_count) {
            (1, _) => first,
            (_, 1) => same_year,
            _ => None,
        })
    }

    /// The songs tied to the library album with row id `id`, in disc then track order.
    fn linked_songs(&self, id: i64) -> Result<Vec<Song>> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ",
            song_columns!(),
            " FROM songs WHERE album_id = ?1 \
             ORDER BY coalesce(disc_number, 1), coalesce(track_number, 4294967296), id"
        ))?;
        let rows = stmt.query_map([id], row_to_song)?;
        collect(rows, 32)
    }

    /// Every playlist, in the order the source listed them.
    pub fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT library_id, catalog_id, name, description, curator, artwork, track_count, \
             last_modified, can_edit FROM playlists ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Playlist {
                library_id: r.get(0)?,
                catalog_id: r.get(1)?,
                name: r.get(2)?,
                description: r.get(3)?,
                curator: r.get(4)?,
                artwork: r.get(5)?,
                track_count: r.get(6)?,
                last_modified: r.get(7)?,
                can_edit: r.get(8)?,
            })
        })?;
        collect(rows, 64)
    }

    /// The tracks of a playlist in playlist order, duplicates included. `playlist_library_id`
    /// is the `p.xxxx` id; a catalogue `pl.xxxx` id is accepted too. Unknown ids give an empty
    /// list.
    pub fn playlist_songs(&self, playlist_library_id: &str) -> Result<Vec<Song>> {
        const BY_LIBRARY_ID: &str = "SELECT t.tracks FROM playlists AS p \
             CROSS JOIN playlist_tracks AS t ON t.playlist_id = p.id \
             WHERE p.library_id = ?1 ORDER BY p.id LIMIT 1";
        const BY_CATALOG_ID: &str = "SELECT t.tracks FROM playlists AS p \
             CROSS JOIN playlist_tracks AS t ON t.playlist_id = p.id \
             WHERE p.catalog_id = ?1 ORDER BY p.id LIMIT 1";
        for sql in [BY_LIBRARY_ID, BY_CATALOG_ID] {
            let mut stmt = self.conn.prepare_cached(sql)?;
            // Decoded straight from SQLite's buffer: the blob is never copied.
            let found = stmt
                .query_row([playlist_library_id], |r| Ok(codec::decode(r.get_ref(0)?.as_blob()?)))
                .optional()?;
            if let Some(songs) = found {
                return songs.with_context(|| format!("reading playlist {playlist_library_id}"));
            }
        }
        Ok(Vec::new())
    }

    /// When the last successful sync committed, as ISO 8601 UTC (`2026-12-12T09:30:00Z`); None
    /// before the first sync.
    pub fn last_synced(&self) -> Result<Option<String>> {
        let mut stmt =
            self.conn.prepare_cached("SELECT value FROM meta WHERE key = 'last_synced'")?;
        Ok(stmt.query_row([], |r| r.get(0)).optional()?)
    }
}

/// Whether opening failed because the file is not a usable database (SQLITE_NOTADB or
/// SQLITE_CORRUPT), as opposed to a lock, a permission or a missing directory.
fn is_damaged(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(f, _))
                if matches!(f.code, rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
        )
    })
}

/// Moves a damaged database and its WAL to `<path>.bad` and `<path>.bad-wal` (replacing older
/// ones) and drops its shared-memory index, so a fresh database can take the path. The WAL goes
/// first and must go: SQLite would replay a leftover one into the new file.
fn set_aside(path: &Path) -> Result<()> {
    let with = |suffix: &str| {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        PathBuf::from(p)
    };
    let wal = with("-wal");
    if wal.exists() {
        std::fs::rename(&wal, with(".bad-wal"))?;
    }
    let _ = std::fs::remove_file(with("-shm"));
    std::fs::rename(path, with(".bad"))?;
    Ok(())
}

/// Reads one song from columns 0 to 13 in [`song_columns!`] order.
pub(crate) fn row_to_song(r: &Row<'_>) -> rusqlite::Result<Song> {
    Ok(Song {
        catalog_id: r.get(0)?,
        library_id: r.get(1)?,
        name: r.get(2)?,
        artist: r.get(3)?,
        album: r.get(4)?,
        album_artist: r.get(5)?,
        duration_ms: r.get(6)?,
        track_number: r.get(7)?,
        disc_number: r.get(8)?,
        year: r.get(9)?,
        genre: r.get(10)?,
        artwork: r.get(11)?,
        explicit: r.get(12)?,
        date_added: r.get(13)?,
    })
}

/// Reads one album from `catalog_id, library_id, name, artist, year, track_count, artwork,
/// date_added`.
pub(crate) fn row_to_album(r: &Row<'_>) -> rusqlite::Result<Album> {
    Ok(Album {
        catalog_id: r.get(0)?,
        library_id: r.get(1)?,
        name: r.get(2)?,
        artist: r.get(3)?,
        year: r.get(4)?,
        track_count: r.get(5)?,
        artwork: r.get(6)?,
        date_added: r.get(7)?,
    })
}

pub(crate) fn collect<T>(
    rows: impl Iterator<Item = rusqlite::Result<T>>,
    capacity: usize,
) -> Result<Vec<T>> {
    let mut out = Vec::with_capacity(capacity.min(8192));
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

#[inline]
pub(crate) fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}
