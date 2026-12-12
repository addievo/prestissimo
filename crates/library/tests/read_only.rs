//! `open_read_only`: what another process (prestissimo-mcp) uses to read the player's library. It reads
//! what the player synced and never changes the contents of `library.db`: no write, no rebuild,
//! no move (the tests compare the file's bytes before and after). It is still a connection to a
//! WAL database, though: it creates `-wal` and `-shm` when they are missing, rebuilds the WAL
//! index after an unclean exit, and leaves both files behind when it closes last (an empty WAL
//! stays empty, a full one stays whole). A read in progress holds the player's post-sync
//! checkpoint back, a bounded time; an open connection between reads holds nothing back. The
//! tests pin all of that down.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use prestissimo_library::Library;
use common::*;

/// A fresh, empty folder for one test.
fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("prestissimo-library-ro-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn synced(path: &Path, songs: Vec<prestissimo_library::Song>) {
    let mut lib = Library::open(path).unwrap();
    lib.sync(&FakeSource { songs, ..FakeSource::default() }, &mut |_| {}).unwrap();
}

fn user_version(path: &Path) -> i64 {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    c.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap()
}

/// A digest of the database file's bytes: the same digest, the same file.
fn digest(path: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::fs::read(path).unwrap().hash(&mut h);
    h.finish()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// Whether the WAL and its index (`-shm`) exist next to `path`.
fn sidecars(path: &Path) -> (bool, bool) {
    (with_suffix(path, "-wal").exists(), with_suffix(path, "-shm").exists())
}

fn p95(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() * 95 / 100]
}

#[test]
fn a_missing_library_is_an_error_and_is_never_created() {
    let _g = serial();
    let d = dir("missing");
    let path = d.join("library.db");
    assert!(prestissimo_library::open_read_only(&path).is_err());
    assert!(!path.exists(), "no file was created");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn reads_what_the_player_synced_after_the_player_closed() {
    let _g = serial();
    let d = dir("closed");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "Beyoncé", "I Am"), song("2", "Wings", "Nobody", "Sky")]);
    // The player is gone: its last close checkpointed the WAL into the file and deleted it.
    assert_eq!(sidecars(&path), (false, false));
    let before = digest(&path);
    let lib = prestissimo_library::open_read_only(&path).unwrap();
    assert_eq!(sidecars(&path), (true, true), "a WAL connection: the reader creates the WAL and its index");
    assert_eq!(names(&lib.search("halo", 10).unwrap()), ["Halo"]);
    assert_eq!(lib.song_count().unwrap(), 2);
    drop(lib);
    // The reader was the last to close: it leaves the WAL (empty) and its index behind, and the
    // player's next clean close takes them away.
    assert_eq!(sidecars(&path), (true, true), "a read-only connection leaves the WAL and its index behind");
    assert_eq!(wal_len(&path), 0, "an empty WAL");
    assert_eq!(digest(&path), before, "the database file is unchanged");
    drop(Library::open(&path).unwrap());
    assert_eq!(sidecars(&path), (false, false), "the player's next close removes them");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn sees_a_new_sync_from_a_player_that_is_open_and_never_blocks_it() {
    let _g = serial();
    let d = dir("live");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "A", "B")]);
    let mut writer = Library::open(&path).unwrap();
    let reader = prestissimo_library::open_read_only(&path).unwrap();
    assert_eq!(reader.song_count().unwrap(), 1);
    // The player syncs while the reader keeps its connection open between reads. The one way a
    // reader can hold a sync up is the post-sync checkpoint waiting for a read in progress (150 ms
    // an attempt, three attempts); between reads there is none, so the checkpoint empties the
    // WAL at once.
    let t = Instant::now();
    writer
        .sync(&FakeSource { songs: vec![song("1", "Halo", "A", "B"), song("2", "Crown", "C", "D")], ..FakeSource::default() }, &mut |_| {})
        .unwrap();
    let took = t.elapsed();
    eprintln!("small sync beside an open reader: {:.2} ms", ms(took));
    assert_eq!(wal_len(&path), 0, "the checkpoint emptied the WAL: the reader held nothing back");
    assert!(took < Duration::from_millis(150), "sync took {took:?}, as long as a checkpoint wait");
    // And the reader's next query sees it.
    assert_eq!(names(&reader.search("crown", 10).unwrap()), ["Crown"]);
    drop((reader, writer));
    let _ = std::fs::remove_dir_all(&d);
}

/// The usual order: prestissimo-mcp answers a tool call while the player is closed, then the player starts
/// and syncs with the reader still open, quits, and the reader closes last.
#[test]
fn a_reader_open_first_lets_the_player_start_and_sync_then_closes_last() {
    let _g = serial();
    let d = dir("reader-first");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "A", "B")]);
    let before = digest(&path);
    let reader = prestissimo_library::open_read_only(&path).unwrap();
    assert_eq!(names(&reader.search("halo", 10).unwrap()), ["Halo"]);
    assert_eq!(digest(&path), before, "reading changed nothing in the file");

    let t = Instant::now();
    let mut player = Library::open(&path).unwrap();
    let opened = t.elapsed();
    let next = FakeSource {
        songs: (0..20_000).map(|i| song(&i.to_string(), &format!("After {i}"), "Artist", "Album")).collect(),
        ..FakeSource::default()
    };
    let t = Instant::now();
    player.sync(&next, &mut |_| {}).unwrap();
    let took = t.elapsed();
    eprintln!("player open beside a reader {:.2} ms, 20,000-song sync {:.0} ms", ms(opened), ms(took));
    assert!(opened < OPEN_BUDGET, "the player's open took {opened:?}");
    assert!(took < SYNC_BUDGET, "the sync took {took:?}");
    let wal = wal_len(&path);
    assert!(wal < 1 << 20, "WAL is {wal} bytes after the sync: the reader held the checkpoint back");
    assert_eq!(reader.song_count().unwrap(), 20_000);
    assert_eq!(names(&reader.search("after 19999", 10).unwrap()), ["After 19999"]);

    drop(player);
    let synced_bytes = digest(&path);
    drop(reader);
    assert_eq!(digest(&path), synced_bytes, "the reader's last close changed nothing in the file");
    assert_eq!(wal_len(&path), 0, "the WAL it leaves behind is empty");
    assert_eq!(Library::open(&path).unwrap().song_count().unwrap(), 20_000, "the next start finds it whole");
    let _ = std::fs::remove_dir_all(&d);
}

/// The player died after a full-library sync committed but before its checkpoint (a reader held
/// its snapshot across the sync), and prestissimo-mcp is the first to open the files it left.
#[test]
fn a_read_only_first_open_over_a_full_wal_from_an_unclean_exit_reads_it_and_keeps_it() {
    let _g = serial();
    let big = big_library(3);
    let live = dir("unclean-live");
    let d = dir("unclean");
    let (live_path, path) = (live.join("library.db"), d.join("library.db"));
    let wal = {
        let mut writer = Library::open(&live_path).unwrap();
        let pinned = rusqlite::Connection::open(&live_path).unwrap();
        pinned.execute_batch("BEGIN; SELECT count(*) FROM songs;").unwrap();
        writer.sync(&big.source, &mut |_| {}).unwrap();
        let wal = wal_len(&live_path);
        assert!(wal > 8 << 20, "expected a full WAL, found {wal} bytes");
        // The files as a crash leaves them: both connections still open, no index.
        std::fs::write(&path, std::fs::read(&live_path).unwrap()).unwrap();
        std::fs::write(with_suffix(&path, "-wal"), std::fs::read(with_suffix(&live_path, "-wal")).unwrap()).unwrap();
        pinned.execute_batch("COMMIT").unwrap();
        wal
    };
    let _ = std::fs::remove_dir_all(&live);
    let before = digest(&path);

    // The open rebuilds the WAL index from the WAL (its first read).
    let t = Instant::now();
    let reader = prestissimo_library::open_read_only(&path).unwrap();
    let opened = t.elapsed();
    assert_eq!(reader.song_count().unwrap(), 50_000, "the sync is read from the WAL");
    assert_eq!(reader.playlist_songs(&big.big_playlist).unwrap().len(), 5_000);
    assert!(!reader.search("lo", 25).unwrap().is_empty());
    assert_eq!(digest(&path), before, "reading through the WAL changed nothing in the file");
    // The last to close cannot copy the WAL into a file it opened for reading, so the WAL must
    // stay as it is: deleting it would lose the sync.
    drop(reader);
    assert_eq!(digest(&path), before, "the reader's last close changed nothing in the file");
    assert_eq!(wal_len(&path), wal, "the WAL is left whole");
    eprintln!("read-only first open over a {:.1} MB WAL: {:.2} ms", wal as f64 / 1048576.0, ms(opened));
    assert!(opened < RECOVERY_OPEN_BUDGET, "the open took {opened:?}");

    // Until the player runs again, every prestissimo-mcp call (open, checked search, close) is a first
    // open over that WAL and rebuilds its index again.
    let qs = queries(&big, 20, 5);
    let calls: Vec<Duration> = qs
        .iter()
        .map(|q| {
            let t = Instant::now();
            let reader = prestissimo_library::open_read_only(&path).unwrap();
            drop(reader.read_checked(|l| l.search(q, 25)).unwrap());
            drop(reader);
            t.elapsed()
        })
        .collect();
    let per_call = p95(calls.clone());
    let fastest = calls.iter().min().copied().unwrap_or_default();
    eprintln!("per call over the leftover WAL: p95 {:.2} ms, fastest {:.2} ms", ms(per_call), ms(fastest));
    assert_eq!(digest(&path), before, "the calls changed nothing in the file");
    assert_eq!(wal_len(&path), wal, "and left the WAL whole");
    assert!(per_call < RECOVERY_OPEN_BUDGET, "a call over the leftover WAL took {per_call:?} (p95)");
    // The player's next start replays it.
    let lib = Library::open(&path).unwrap();
    assert_eq!(lib.song_count().unwrap(), 50_000);
    drop(lib);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_library_of_another_schema_version_is_an_error_and_is_left_alone() {
    let _g = serial();
    let d = dir("version");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "A", "B")]);
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.pragma_update(None, "user_version", 1).unwrap();
    }
    let err = prestissimo_library::open_read_only(&path).unwrap_err();
    assert!(format!("{err:#}").contains("schema version 1"), "{err:#}");
    // Nothing was rebuilt: the version and the data are still there.
    assert_eq!(user_version(&path), 1);
    let c = rusqlite::Connection::open(&path).unwrap();
    let n: i64 = c.query_row("SELECT count(*) FROM songs", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
    drop(c);
    let _ = std::fs::remove_dir_all(&d);
}

/// A connection kept across calls: a player of another version changes the file under it.
#[test]
fn read_checked_refuses_a_library_whose_schema_version_changed_after_the_open() {
    let _g = serial();
    let d = dir("version-later");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "A", "B")]);
    let reader = prestissimo_library::open_read_only(&path).unwrap();
    assert_eq!(reader.read_checked(|l| l.song_count()).unwrap(), 1);
    let ours = user_version(&path);
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.pragma_update(None, "user_version", ours + 1).unwrap();
    }
    let mut ran = false;
    let err = reader
        .read_checked(|l| {
            ran = true;
            l.song_count()
        })
        .unwrap_err();
    assert!(!ran, "the read did not run");
    assert!(format!("{err:#}").contains(&format!("schema version {}", ours + 1)), "{err:#}");
    drop(reader);
    assert_eq!(user_version(&path), ours + 1, "and nothing was reset");
    let _ = std::fs::remove_dir_all(&d);
}

/// The only way a reader holds the player up: a read in progress during the post-sync
/// checkpoint. The checkpoint waits for it a bounded time, then leaves the WAL for later.
#[test]
fn a_read_in_progress_sees_one_snapshot_and_holds_the_checkpoint_back_a_bounded_time() {
    let _g = serial();
    let d = dir("snapshot");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "A", "B")]);
    let mut player = Library::open(&path).unwrap();
    let reader = prestissimo_library::open_read_only(&path).unwrap();
    let next = FakeSource { songs: vec![song("1", "Halo", "A", "B"), song("2", "Crown", "C", "D")], ..FakeSource::default() };
    let took = reader
        .read_checked(|l| {
            let before = l.song_count()?;
            let t = Instant::now();
            player.sync(&next, &mut |_| {})?;
            let took = t.elapsed();
            assert_eq!(l.song_count()?, before, "one snapshot: the commit is not seen mid-read");
            Ok(took)
        })
        .unwrap();
    eprintln!("sync during a read: {:.0} ms", ms(took));
    assert!(wal_len(&path) > 0, "the checkpoint could not empty the WAL during the read");
    // Three attempts of a 150 ms busy timeout; SQLite waits in short sleeps that Windows rounds
    // up to its 15.6 ms timer tick, so each attempt takes about 230 ms (about 700 ms in all).
    assert!(took < Duration::from_millis(1000), "the checkpoint wait is bounded: {took:?}");
    assert_eq!(reader.read_checked(|l| l.song_count()).unwrap(), 2, "the next read sees the sync");
    drop((reader, player));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_damaged_file_is_an_error_and_is_not_moved_aside() {
    let _g = serial();
    let d = dir("damaged");
    let path = d.join("library.db");
    std::fs::write(&path, b"this is not a database, just some bytes that are long enough to look like a header.......").unwrap();
    let before = digest(&path);
    assert!(prestissimo_library::open_read_only(&path).is_err());
    assert!(path.exists(), "the file stays where it is");
    assert_eq!(digest(&path), before);
    let leftovers: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(leftovers.len(), 1, "no .bad copy and no new files: {leftovers:?}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn writes_through_a_read_only_library_fail_and_change_nothing() {
    let _g = serial();
    let d = dir("write");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "A", "B")]);
    let before = digest(&path);
    let mut lib = prestissimo_library::open_read_only(&path).unwrap();
    assert!(lib.sync(&FakeSource::default(), &mut |_| {}).is_err(), "an empty sync would have wiped it");
    drop(lib);
    assert_eq!(digest(&path), before);
    assert_eq!(Library::open(&path).unwrap().song_count().unwrap(), 1);
    let _ = std::fs::remove_dir_all(&d);
}

/// What prestissimo-mcp does per library call (open, checked search, close), at the 95th percentile.
/// Measured about 2 ms with the player closed and 1.6 ms with it open.
const PER_CALL_P95_BUDGET: Duration = Duration::from_millis(10);

#[test]
fn opening_and_searching_a_50k_library_read_only_is_fast() {
    let _g = serial();
    let d = dir("big");
    let path = d.join("library.db");
    let big = big_library(7);
    {
        let mut lib = Library::open(&path).unwrap();
        lib.sync(&big.source, &mut |_| {}).unwrap();
    }
    let qs = queries(&big, 200, 11);
    let timed = |f: &mut dyn FnMut()| {
        let t = Instant::now();
        f();
        t.elapsed()
    };

    // One connection kept open: plain searches, then searches through read_checked.
    let t = Instant::now();
    let lib = prestissimo_library::open_read_only(&path).unwrap();
    let opened = t.elapsed();
    let plain = p95(qs.iter().map(|q| timed(&mut || drop(lib.search(q, 25).unwrap()))).collect());
    let checked = p95(qs.iter().map(|q| timed(&mut || drop(lib.read_checked(|l| l.search(q, 25)).unwrap()))).collect());
    drop(lib);

    // A connection per call: with the player closed (each call then re-initialises the WAL index
    // the previous call left behind) and with the player open.
    let per_call = || {
        let times = qs
            .iter()
            .map(|q| {
                timed(&mut || {
                    let lib = prestissimo_library::open_read_only(&path).unwrap();
                    drop(lib.read_checked(|l| l.search(q, 25)).unwrap());
                })
            })
            .collect();
        p95(times)
    };
    let alone = per_call();
    let player = Library::open(&path).unwrap();
    let beside = per_call();
    drop(player);

    println!(
        "read-only open {:.2} ms; search p95 {:.3} ms plain, {:.3} ms checked; per call (open, \
         checked search, close) p95 {:.2} ms with the player closed, {:.2} ms with it open; {} queries",
        ms(opened),
        ms(plain),
        ms(checked),
        ms(alone),
        ms(beside),
        qs.len()
    );
    assert!(opened < OPEN_BUDGET, "open took {opened:?}");
    assert!(plain < SEARCH_P95_BUDGET, "search p95 {plain:?}");
    assert!(checked < SEARCH_P95_BUDGET, "checked search p95 {checked:?}");
    assert!(alone < PER_CALL_P95_BUDGET, "per call, player closed, p95 {alone:?}");
    assert!(beside < PER_CALL_P95_BUDGET, "per call, player open, p95 {beside:?}");
    let _ = std::fs::remove_dir_all(&d);
}
