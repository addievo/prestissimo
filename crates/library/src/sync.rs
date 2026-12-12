//! Full refresh from a [`LibrarySource`].
//!
//! Phase one fetches everything (the slow, networked part) without touching the database, so a
//! failed fetch changes nothing and holds no lock. Phase two plans the ids and orders in memory,
//! and phase three writes it all in one IMMEDIATE transaction. Readers on other connections see
//! the previous library until the commit (WAL).

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};

use crate::codec;
use crate::fold::{contains_words, fold, fold_for_index, fold_into};
use crate::schema;
use crate::{Album, LibrarySource, Playlist, Song, SyncProgress, SyncStats};

pub const STAGE_SONGS: &str = "songs";
pub const STAGE_ALBUMS: &str = "albums";
pub const STAGE_PLAYLISTS: &str = "playlists";
pub const STAGE_PLAYLIST_TRACKS: &str = "playlist tracks";
pub const STAGE_SAVING: &str = "saving";
pub const STAGE_DONE: &str = "done";

/// Rows written between two "saving" progress reports.
const SAVE_REPORT_EVERY: usize = 8192;

/// How long one attempt of the post-sync checkpoint waits for readers to leave the query they
/// are in, and how many attempts it makes. Reads take milliseconds, so the first attempt
/// normally succeeds; the bound keeps a reader that never lets go from stalling the sync. The
/// nominal worst case is 3 x 150 ms, but SQLite's busy handler sleeps in steps, so on Windows a
/// sync racing a read has been measured at about 700 ms.
const CHECKPOINT_WAIT: Duration = Duration::from_millis(150);
const CHECKPOINT_ATTEMPTS: usize = 3;

/// Separates title and artist inside an album key. Folded text never contains it.
pub const ALBUM_KEY_SEPARATOR: char = '\u{1f}';

/// Writes the key that files a song under an album: folded title, separator, folded artist.
pub fn album_key(title: &str, artist: &str, out: &mut String) {
    out.clear();
    fold_into(title, out);
    out.push(ALBUM_KEY_SEPARATOR);
    fold_into(artist, out);
}

/// Playlists whose tracks are fetched at the same time.
const PLAYLIST_WORKERS: usize = 3;

/// The tracks of every playlist, in playlist order, `PLAYLIST_WORKERS` at a time. The first
/// failure (in playlist order) fails the whole fetch; workers stop taking new playlists once
/// one has failed.
fn playlist_tracks(source: &dyn LibrarySource, playlists: &[Playlist]) -> Result<Vec<Vec<Song>>> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    let n = playlists.len();
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let results: Mutex<Vec<Option<Result<Vec<Song>>>>> = Mutex::new((0..n).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..PLAYLIST_WORKERS.min(n) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n || failed.load(Ordering::Relaxed) {
                    return;
                }
                let p = &playlists[i];
                let r = source
                    .playlist_tracks(p)
                    .with_context(|| format!("fetching the tracks of playlist \"{}\"", p.name));
                if r.is_err() {
                    failed.store(true, Ordering::Relaxed);
                }
                results.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
            });
        }
    });
    let results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::with_capacity(n);
    for r in results {
        match r {
            Some(r) => out.push(r?),
            // Skipped after an earlier failure, which the loop has already returned.
            None => anyhow::bail!("a playlist fetch was skipped after a failure"),
        }
    }
    Ok(out)
}

pub fn sync(
    conn: &mut Connection,
    source: &dyn LibrarySource,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<SyncStats> {
    let started = Instant::now();

    // Apple answers each library page in about a second, so the collections are fetched at
    // once: songs here (its progress callback stays on this thread), albums and playlists (with
    // their tracks, a few playlists at a time) on scoped threads. Progress is reported in the
    // same stage order as a sequential fetch.
    let (songs, albums, (playlists, tracks)) = std::thread::scope(|s| -> Result<_> {
        let albums = s.spawn(|| source.albums().context("fetching the library albums"));
        let playlists = s.spawn(|| -> Result<(Vec<Playlist>, Vec<Vec<Song>>)> {
            let playlists = source.playlists().context("fetching the library playlists")?;
            let tracks = playlist_tracks(source, &playlists)?;
            Ok((playlists, tracks))
        });
        progress(SyncProgress { stage: STAGE_SONGS, done: 0, total: None });
        let songs = source
            .songs(&mut |done, total| progress(SyncProgress { stage: STAGE_SONGS, done, total }))
            .context("fetching the library songs");
        let albums = albums.join().map_err(|_| anyhow::anyhow!("the album fetch panicked"))?;
        let playlists = playlists.join().map_err(|_| anyhow::anyhow!("the playlist fetch panicked"))?;
        Ok((songs?, albums?, playlists?))
    })?;
    let n = songs.len();
    progress(SyncProgress { stage: STAGE_SONGS, done: n, total: Some(n) });
    progress(SyncProgress { stage: STAGE_ALBUMS, done: albums.len(), total: Some(albums.len()) });
    let np = playlists.len();
    progress(SyncProgress { stage: STAGE_PLAYLISTS, done: np, total: Some(np) });
    progress(SyncProgress { stage: STAGE_PLAYLIST_TRACKS, done: np, total: Some(np) });

    let plan = Plan::new(&songs, &albums);
    write(conn, &songs, &albums, &playlists, &tracks, &plan, progress)?;
    truncate_wal(conn)?;

    let stats = SyncStats {
        songs: n,
        albums: albums.len(),
        playlists: np,
        millis: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
    };
    progress(SyncProgress { stage: STAGE_DONE, done: n, total: Some(n) });
    Ok(stats)
}

/// Copies the committed library from the WAL into the database file and truncates the WAL, so
/// an unclean exit before the next clean close leaves nothing big for the next open to replay
/// (replaying a full-library WAL costs that open tens of milliseconds). A reader in the middle of
/// a query still holds the previous snapshot; the checkpoint waits for it, a bounded number of
/// times. Best effort: if a reader never lets go, the WAL is truncated at the next clean close.
fn truncate_wal(conn: &Connection) -> Result<()> {
    conn.busy_timeout(CHECKPOINT_WAIT)?;
    for _ in 0..CHECKPOINT_ATTEMPTS {
        // Columns: busy, frames in the WAL, frames checkpointed. Busy is 0 once it is empty.
        let busy = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(0));
        if matches!(busy, Ok(0)) {
            break;
        }
    }
    conn.busy_timeout(schema::BUSY_TIMEOUT)?;
    Ok(())
}

/// Folded keys of one song, computed once for all the sorts.
struct Keys {
    name: String,
    artist: String,
    album: String,
    album_artist: String,
    name_len: usize,
    disc: u32,
    track: u32,
}

/// Where a song is filed: under a library album, or under its own title and artist.
enum AlbumLink {
    /// The id of the library album row.
    Album(u32),
    /// No library album claimed the song: its album key (see [`album_key`]).
    Key(String),
}

/// Ids, orders and album links, decided before the transaction opens.
struct Plan {
    /// `search_order[k]` is the index in `songs` of the song stored with id `k + 1`.
    search_order: Vec<u32>,
    /// Album of each song (by index in `songs`).
    album_links: Vec<AlbumLink>,
    /// Song ids in each browse order, indexed like the `schema::SORT_*` codes.
    browse: [Vec<u32>; 4],
    /// Album indices in browse order (album id `k + 1` is `albums[album_order[k]]`).
    album_order: Vec<u32>,
}

/// The library albums, searchable by folded title and artist, for tying songs to them.
struct AlbumIndex<'a> {
    albums: &'a [Album],
    titles: Vec<String>,
    artists: Vec<String>,
    /// Album indices sorted by (title, artist, index): one title, or one title and artist, is
    /// a contiguous run.
    by_key: Vec<u32>,
    /// The folded keys of every song, and (built on first need) the set of their track
    /// artists: an album by one of those is a performer's album, not a compilation.
    keys: &'a [Keys],
    performers: OnceCell<HashSet<&'a str>>,
}

impl<'a> AlbumIndex<'a> {
    fn new(albums: &'a [Album], keys: &'a [Keys]) -> AlbumIndex<'a> {
        let titles: Vec<String> = albums.iter().map(|a| fold(&a.name)).collect();
        let artists: Vec<String> = albums.iter().map(|a| fold(&a.artist)).collect();
        let mut by_key: Vec<u32> = (0..albums.len() as u32).collect();
        by_key.sort_unstable_by(|&a, &b| {
            let (i, j) = (a as usize, b as usize);
            titles[i].cmp(&titles[j]).then_with(|| artists[i].cmp(&artists[j])).then(a.cmp(&b))
        });
        AlbumIndex { albums, titles, artists, by_key, keys, performers: OnceCell::new() }
    }

    fn is_performer(&self, artist: &str) -> bool {
        self.performers
            .get_or_init(|| self.keys.iter().map(|k| k.artist.as_str()).collect())
            .contains(artist)
    }

    /// The albums titled `title`.
    fn titled(&self, title: &str) -> &[u32] {
        let lo = self.by_key.partition_point(|&i| self.titles[i as usize].as_str() < title);
        let n = self.by_key[lo..].partition_point(|&i| self.titles[i as usize] == title);
        &self.by_key[lo..lo + n]
    }

    /// The albums of `titled` (one title) whose artist is `artist`.
    fn by_artist<'s>(&self, titled: &'s [u32], artist: &str) -> &'s [u32] {
        let lo = titled.partition_point(|&i| self.artists[i as usize].as_str() < artist);
        let n = titled[lo..].partition_point(|&i| self.artists[i as usize] == artist);
        &titled[lo..lo + n]
    }

    /// The album `song` belongs to, if the library holds it and the song's tags say which one.
    ///
    /// By title and album artist first, then title and track artist. Failing both, a title only
    /// one album has. When several albums share the title (two "Greatest Hits"): the one by an
    /// artist the track credits ("Queen & David Bowie" on Queen's). If the track credits none of
    /// them it is on a compilation, so albums by artists who perform other library songs drop
    /// out ("Waterloo" by ABBA goes to the Various Artists one, not Queen's); the song's year,
    /// then its artwork, pick among what is left. With only performers' albums left, nothing but
    /// the artwork is trusted. A song still ambiguous after that is left unlinked rather than
    /// filed under another artist's album.
    fn link(&self, song: &Song, k: &Keys) -> Option<u32> {
        if k.album.is_empty() {
            return None;
        }
        let titled = self.titled(&k.album);
        if titled.is_empty() {
            return None;
        }
        let pair = self.by_artist(titled, &k.album_artist);
        if !pair.is_empty() {
            return Some(self.same_artist(pair, song));
        }
        if k.artist != k.album_artist {
            let pair = self.by_artist(titled, &k.artist);
            if !pair.is_empty() {
                return Some(self.same_artist(pair, song));
            }
        }
        if let [only] = titled {
            return Some(*only);
        }
        let credited: Vec<u32> = titled
            .iter()
            .copied()
            .filter(|&i| {
                let artist = &self.artists[i as usize];
                contains_words(&k.artist, artist)
                    || contains_words(&k.album_artist, artist)
                    || contains_words(artist, &k.artist)
            })
            .collect();
        match credited[..] {
            [only] => Some(only),
            [] => {
                let compilations: Vec<u32> = titled
                    .iter()
                    .copied()
                    .filter(|&i| !self.is_performer(&self.artists[i as usize]))
                    .collect();
                match compilations[..] {
                    [only] => Some(only),
                    [] => self.unique_artwork(titled, song),
                    _ => self.unique_year_or_artwork(&compilations, song),
                }
            }
            [first, ..] => {
                let one_artist =
                    credited.iter().all(|&i| self.artists[i as usize] == self.artists[first as usize]);
                if one_artist {
                    Some(self.same_artist(&credited, song))
                } else {
                    self.unique_year_or_artwork(&credited, song)
                }
            }
        }
    }

    /// One of several albums with the same title and artist (a self-titled debut and a later
    /// self-titled album, a reissue): the one from the song's year, else the one with its
    /// artwork, else the first. Albums nothing tells apart get all their songs on the first.
    fn same_artist(&self, pair: &[u32], song: &Song) -> u32 {
        match pair {
            [only] => *only,
            _ => self.unique_year_or_artwork(pair, song).unwrap_or(pair[0]),
        }
    }

    fn unique_year_or_artwork(&self, pool: &[u32], song: &Song) -> Option<u32> {
        let year = song.year.and_then(|y| self.unique(pool, |a| a.year == Some(y)));
        year.or_else(|| self.unique_artwork(pool, song))
    }

    fn unique_artwork(&self, pool: &[u32], song: &Song) -> Option<u32> {
        let art = song.artwork.as_deref()?;
        self.unique(pool, |a| a.artwork.as_deref() == Some(art))
    }

    /// The only album of `pool` that satisfies `pred`.
    fn unique(&self, pool: &[u32], pred: impl Fn(&Album) -> bool) -> Option<u32> {
        let mut found = None;
        for &i in pool {
            if pred(&self.albums[i as usize]) {
                if found.is_some() {
                    return None;
                }
                found = Some(i);
            }
        }
        found
    }
}

impl Plan {
    fn new(songs: &[Song], albums: &[Album]) -> Plan {
        let keys: Vec<Keys> = songs
            .iter()
            .map(|s| Keys {
                name: fold(&s.name),
                artist: fold(&s.artist),
                album: fold(&s.album),
                album_artist: fold(s.album_artist.as_deref().unwrap_or(&s.artist)),
                name_len: s.name.chars().count(),
                disc: s.disc_number.unwrap_or(1),
                track: s.track_number.unwrap_or(u32::MAX),
            })
            .collect();
        let all = || (0..songs.len() as u32).collect::<Vec<u32>>();

        // Search tie-break order: shorter names first, then name, artist, album.
        let mut search_order = all();
        search_order.sort_unstable_by(|&a, &b| {
            let (x, y) = (&keys[a as usize], &keys[b as usize]);
            x.name_len
                .cmp(&y.name_len)
                .then_with(|| x.name.cmp(&y.name))
                .then_with(|| x.artist.cmp(&y.artist))
                .then_with(|| x.album.cmp(&y.album))
                .then(a.cmp(&b))
        });
        let mut id_of = vec![0u32; songs.len()];
        for (k, &i) in search_order.iter().enumerate() {
            id_of[i as usize] = k as u32 + 1;
        }

        let by = |cmp: &dyn Fn(&Keys, &Keys, u32, u32) -> Ordering| {
            let mut order = all();
            order.sort_unstable_by(|&a, &b| cmp(&keys[a as usize], &keys[b as usize], a, b));
            order.into_iter().map(|i| id_of[i as usize]).collect::<Vec<u32>>()
        };
        let by_name = by(&|x, y, a, b| {
            x.name
                .cmp(&y.name)
                .then_with(|| x.artist.cmp(&y.artist))
                .then_with(|| x.album.cmp(&y.album))
                .then(x.disc.cmp(&y.disc))
                .then(x.track.cmp(&y.track))
                .then(a.cmp(&b))
        });
        let by_artist = by(&|x, y, a, b| {
            x.artist
                .cmp(&y.artist)
                .then_with(|| x.album.cmp(&y.album))
                .then(x.disc.cmp(&y.disc))
                .then(x.track.cmp(&y.track))
                .then_with(|| x.name.cmp(&y.name))
                .then(a.cmp(&b))
        });
        let by_album = by(&|x, y, a, b| {
            x.album
                .cmp(&y.album)
                .then_with(|| x.album_artist.cmp(&y.album_artist))
                .then(x.disc.cmp(&y.disc))
                .then(x.track.cmp(&y.track))
                .then_with(|| x.name.cmp(&y.name))
                .then(a.cmp(&b))
        });
        let by_date = by(&|x, y, a, b| {
            let (da, db) = (&songs[a as usize].date_added, &songs[b as usize].date_added);
            let date = match (da, db) {
                (Some(p), Some(q)) => q.cmp(p),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            };
            date.then_with(|| x.name.cmp(&y.name)).then(a.cmp(&b))
        });

        // Albums: browse order (which is also the row id) and the song links.
        let index = AlbumIndex::new(albums, &keys);
        let mut album_order: Vec<u32> = (0..albums.len() as u32).collect();
        album_order.sort_unstable_by(|&a, &b| {
            let (i, j) = (a as usize, b as usize);
            index.artists[i]
                .cmp(&index.artists[j])
                .then(albums[i].year.unwrap_or(u16::MAX).cmp(&albums[j].year.unwrap_or(u16::MAX)))
                .then_with(|| index.titles[i].cmp(&index.titles[j]))
                .then(a.cmp(&b))
        });
        let mut album_id = vec![0u32; albums.len()];
        for (k, &i) in album_order.iter().enumerate() {
            album_id[i as usize] = k as u32 + 1;
        }
        let album_links = songs
            .iter()
            .zip(&keys)
            .map(|(song, k)| match index.link(song, k) {
                Some(i) => AlbumLink::Album(album_id[i as usize]),
                None => {
                    let mut key = String::with_capacity(k.album.len() + k.album_artist.len() + 1);
                    key.push_str(&k.album);
                    key.push(ALBUM_KEY_SEPARATOR);
                    key.push_str(&k.album_artist);
                    AlbumLink::Key(key)
                }
            })
            .collect();

        let mut browse: [Vec<u32>; 4] = Default::default();
        browse[schema::SORT_NAME as usize] = by_name;
        browse[schema::SORT_ARTIST as usize] = by_artist;
        browse[schema::SORT_ALBUM as usize] = by_album;
        browse[schema::SORT_DATE_ADDED as usize] = by_date;
        Plan { search_order, album_links, browse, album_order }
    }
}

fn write(
    conn: &mut Connection,
    songs: &[Song],
    albums: &[Album],
    playlists: &[Playlist],
    tracks: &[Vec<Song>],
    plan: &Plan,
    progress: &mut dyn FnMut(SyncProgress),
) -> Result<()> {
    let total = songs.len() + albums.len() + playlists.len();
    let mut done = 0usize;
    let mut next_report = 0usize;
    let mut report = |done: usize, progress: &mut dyn FnMut(SyncProgress)| {
        if done >= next_report {
            progress(SyncProgress { stage: STAGE_SAVING, done, total: Some(total) });
            next_report = done + SAVE_REPORT_EVERY;
        }
    };
    report(0, progress);

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("starting the library write")?;
    tx.execute_batch(
        "DELETE FROM songs;
         DELETE FROM song_order;
         DELETE FROM albums;
         DELETE FROM playlists;
         DELETE FROM playlist_tracks;
         INSERT INTO songs_fts(songs_fts) VALUES ('delete-all');",
    )
    .context("clearing the previous library")?;

    {
        let mut insert_song = tx.prepare(
            "INSERT INTO songs(id, catalog_id, library_id, name, artist, album, album_artist, \
             duration_ms, track_number, disc_number, year, genre, artwork, explicit, date_added, \
             album_id, album_key) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        )?;
        let mut insert_fts = tx.prepare(
            "INSERT INTO songs_fts(rowid, name, artist, album) VALUES (?1, ?2, ?3, ?4)",
        )?;
        let (mut name, mut artist, mut album) = (String::new(), String::new(), String::new());
        for (k, &i) in plan.search_order.iter().enumerate() {
            let s = &songs[i as usize];
            let id = k as i64 + 1;
            let (album_id, album_key) = match &plan.album_links[i as usize] {
                AlbumLink::Album(album) => (Some(*album), None),
                AlbumLink::Key(key) => (None, Some(key.as_str())),
            };
            insert_song.execute(params![
                id,
                s.catalog_id,
                s.library_id,
                s.name,
                s.artist,
                s.album,
                s.album_artist,
                s.duration_ms,
                s.track_number,
                s.disc_number,
                s.year,
                s.genre,
                s.artwork,
                s.explicit,
                s.date_added,
                album_id,
                album_key,
            ])?;
            fold_for_index(&s.name, &mut name);
            fold_for_index(&s.artist, &mut artist);
            fold_for_index(&s.album, &mut album);
            insert_fts.execute(params![id, name, artist, album])?;
            done += 1;
            report(done, progress);
        }

        let mut insert_order =
            tx.prepare("INSERT INTO song_order(sort, pos, song_id) VALUES (?1, ?2, ?3)")?;
        for (sort, ids) in plan.browse.iter().enumerate() {
            for (pos, &id) in ids.iter().enumerate() {
                insert_order.execute(params![sort as i64, pos as i64, id])?;
            }
        }

        let mut insert_album = tx.prepare(
            "INSERT INTO albums(id, catalog_id, library_id, name, artist, year, track_count, \
             artwork, date_added, key) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut key = String::new();
        for (k, &i) in plan.album_order.iter().enumerate() {
            let a = &albums[i as usize];
            album_key(&a.name, &a.artist, &mut key);
            insert_album.execute(params![
                k as i64 + 1,
                a.catalog_id,
                a.library_id,
                a.name,
                a.artist,
                a.year,
                a.track_count,
                a.artwork,
                a.date_added,
                key,
            ])?;
            done += 1;
            report(done, progress);
        }

        let mut insert_playlist = tx.prepare(
            "INSERT INTO playlists(id, library_id, catalog_id, name, description, curator, \
             artwork, track_count, last_modified, can_edit) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut insert_tracks =
            tx.prepare("INSERT INTO playlist_tracks(playlist_id, tracks) VALUES (?1, ?2)")?;
        let mut blob = Vec::new();
        for (k, (p, items)) in playlists.iter().zip(tracks).enumerate() {
            let id = k as i64 + 1;
            insert_playlist.execute(params![
                id,
                p.library_id,
                p.catalog_id,
                p.name,
                p.description,
                p.curator,
                p.artwork,
                p.track_count,
                p.last_modified,
                p.can_edit,
            ])?;
            codec::encode(items, &mut blob);
            insert_tracks.execute(params![id, blob])?;
            done += 1;
            report(done, progress);
        }
    }

    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES ('song_count', ?1)",
        [songs.len() as i64],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) \
         VALUES ('last_synced', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))",
        [],
    )?;
    progress(SyncProgress { stage: STAGE_SAVING, done: total, total: Some(total) });
    tx.commit().context("committing the library")?;
    Ok(())
}
