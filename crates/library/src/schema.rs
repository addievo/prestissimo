//! The database layout and its version check.
//!
//! The library is a cache of what Apple holds, so a schema change never migrates rows: when
//! `PRAGMA user_version` differs from [`VERSION`] every table is dropped and recreated, and the
//! next sync fills it again.

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior};

/// Bump on any change below, or to what the index holds (`fold.rs`).
pub const VERSION: i64 = 3;

/// Sort codes stored in `song_order.sort`.
pub const SORT_NAME: i64 = 0;
pub const SORT_ARTIST: i64 = 1;
pub const SORT_ALBUM: i64 = 2;
pub const SORT_DATE_ADDED: i64 = 3;

/// How long a statement waits for another connection's lock before failing.
pub const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// FTS5 in-memory hash before it spills to a segment. Large enough that a full sync of a big
/// library is written as one segment, which keeps every later query on a single b-tree.
const FTS_HASH_BYTES: i64 = 64 * 1024 * 1024;

/// Notes on the layout:
/// - `songs.id` is the search tie-break order (shorter names first), so FTS5, which returns
///   rowids in ascending order, yields every ranking tier already sorted and can stop at LIMIT.
/// - `song_order` holds the four browse orders as (sort, position) -> song, so a page at any
///   offset is a range scan, never an OFFSET walk.
/// - `albums.id` is the browse position (artist, year, name).
/// - `songs.album_id` is the library album a song was tied to at sync time (see `sync.rs`), so
///   a library album lists exactly its own songs. Songs no library album claimed keep
///   `album_key` (folded title, separator, folded album artist) instead, for albums the library
///   does not hold; `albums.key` is the same key, to find a library album by title and artist.
/// - `playlist_tracks` holds each playlist's tracks as one blob (see `codec.rs`), in its own
///   table so listing playlists never touches the track data.
/// - `songs_fts` is contentless: it stores only the folded tokens, with per-column hit lists
///   (detail=column) for the rank function and prefix indexes for 1 to 3 letter prefixes.
const CREATE: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY NOT NULL, value) WITHOUT ROWID;

CREATE TABLE songs(
    id INTEGER PRIMARY KEY,
    catalog_id TEXT,
    library_id TEXT,
    name TEXT NOT NULL,
    artist TEXT NOT NULL,
    album TEXT NOT NULL,
    album_artist TEXT,
    duration_ms INTEGER NOT NULL,
    track_number INTEGER,
    disc_number INTEGER,
    year INTEGER,
    genre TEXT,
    artwork TEXT,
    explicit INTEGER NOT NULL,
    date_added TEXT,
    album_id INTEGER,
    album_key TEXT
);
CREATE INDEX songs_by_album_id ON songs(album_id) WHERE album_id IS NOT NULL;
CREATE INDEX songs_by_album_key ON songs(album_key) WHERE album_key IS NOT NULL;

CREATE TABLE song_order(
    sort INTEGER NOT NULL,
    pos INTEGER NOT NULL,
    song_id INTEGER NOT NULL,
    PRIMARY KEY(sort, pos)
) WITHOUT ROWID;

CREATE TABLE albums(
    id INTEGER PRIMARY KEY,
    catalog_id TEXT,
    library_id TEXT,
    name TEXT NOT NULL,
    artist TEXT NOT NULL,
    year INTEGER,
    track_count INTEGER,
    artwork TEXT,
    date_added TEXT,
    key TEXT NOT NULL
);
CREATE INDEX albums_by_library_id ON albums(library_id);
CREATE INDEX albums_by_catalog_id ON albums(catalog_id);
CREATE INDEX albums_by_key ON albums(key);

CREATE TABLE playlists(
    id INTEGER PRIMARY KEY,
    library_id TEXT,
    catalog_id TEXT,
    name TEXT NOT NULL,
    description TEXT,
    curator TEXT,
    artwork TEXT,
    track_count INTEGER,
    last_modified TEXT,
    can_edit INTEGER NOT NULL
);
CREATE INDEX playlists_by_library_id ON playlists(library_id);
CREATE INDEX playlists_by_catalog_id ON playlists(catalog_id);

CREATE TABLE playlist_tracks(
    playlist_id INTEGER PRIMARY KEY,
    tracks BLOB NOT NULL
);

CREATE VIRTUAL TABLE songs_fts USING fts5(
    name, artist, album,
    content='', columnsize=0, detail=column, tokenize='ascii', prefix='1 2 3'
);
";

/// Connection settings applied on every open. WAL lets a reader on another connection keep
/// reading the previous library while a sync writes the next one.
pub fn configure(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -32768;
         PRAGMA mmap_size = 268435456;
         PRAGMA journal_size_limit = 8388608;",
    )
    .context("configuring the library database")?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.set_prepared_statement_cache_capacity(48);
    Ok(())
}

/// Connection settings for a read-only connection: no journal mode change (that is a write) and
/// `query_only` as a second lock on top of the read-only open.
pub fn configure_read_only(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA query_only = 1;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16384;
         PRAGMA mmap_size = 268435456;",
    )
    .context("configuring a read-only library connection")?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.set_prepared_statement_cache_capacity(48);
    Ok(())
}

/// Creates the schema when the stored version differs (a new file has version 0).
pub fn ensure(conn: &mut Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version == VERSION {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another process may have rebuilt it while this one waited for the write lock.
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != VERSION {
        drop_everything(&tx)?;
        tx.execute_batch(CREATE).context("creating the library schema")?;
        tx.execute(
            "INSERT INTO songs_fts(songs_fts, rank) VALUES ('hashsize', ?1)",
            [FTS_HASH_BYTES],
        )?;
        tx.pragma_update(None, "user_version", VERSION)?;
    }
    tx.commit().context("committing the library schema")?;
    Ok(())
}

/// Drops every user table and view, virtual tables first so their shadow tables go with them.
fn drop_everything(conn: &Connection) -> Result<()> {
    let objects: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT type, name FROM sqlite_schema
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
             ORDER BY (sql LIKE 'CREATE VIRTUAL TABLE%') DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (kind, name) in objects {
        let quoted = name.replace('"', "\"\"");
        let sql = if kind == "view" {
            format!("DROP VIEW IF EXISTS \"{quoted}\"")
        } else {
            format!("DROP TABLE IF EXISTS \"{quoted}\"")
        };
        conn.execute_batch(&sql)?;
    }
    Ok(())
}
