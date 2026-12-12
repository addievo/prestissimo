//! `open_read_only`: what another process (am-mcp) uses to read the player's library. It must
//! read what the player synced, never change the file in any way, and never block the player.

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use am_library::Library;
use common::*;

/// A fresh, empty folder for one test.
fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("am-library-ro-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn synced(path: &std::path::Path, songs: Vec<am_library::Song>) {
    let mut lib = Library::open(path).unwrap();
    lib.sync(&FakeSource { songs, ..FakeSource::default() }, &mut |_| {}).unwrap();
}

fn user_version(path: &std::path::Path) -> i64 {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    c.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap()
}

#[test]
fn a_missing_library_is_an_error_and_is_never_created() {
    let _g = serial();
    let d = dir("missing");
    let path = d.join("library.db");
    assert!(am_library::open_read_only(&path).is_err());
    assert!(!path.exists(), "no file was created");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn reads_what_the_player_synced_after_the_player_closed() {
    let _g = serial();
    let d = dir("closed");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "Beyoncé", "I Am"), song("2", "Wings", "Nobody", "Sky")]);
    // The writer is gone: the last close checkpointed the WAL away.
    let lib = am_library::open_read_only(&path).unwrap();
    assert_eq!(names(&lib.search("halo", 10).unwrap()), ["Halo"]);
    assert_eq!(lib.song_count().unwrap(), 2);
    drop(lib);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn sees_a_new_sync_from_a_player_that_is_open_and_never_blocks_it() {
    let _g = serial();
    let d = dir("live");
    let path = d.join("library.db");
    synced(&path, vec![song("1", "Halo", "A", "B")]);
    let mut writer = Library::open(&path).unwrap();
    let reader = am_library::open_read_only(&path).unwrap();
    assert_eq!(reader.song_count().unwrap(), 1);
    // The player syncs while the reader holds its connection: the sync is not blocked...
    let t = Instant::now();
    writer
        .sync(&FakeSource { songs: vec![song("1", "Halo", "A", "B"), song("2", "Crown", "C", "D")], ..FakeSource::default() }, &mut |_| {})
        .unwrap();
    assert!(t.elapsed() < Duration::from_secs(2), "sync took {:?}", t.elapsed());
    // ...and the reader's next query sees it.
    assert_eq!(names(&reader.search("crown", 10).unwrap()), ["Crown"]);
    drop((reader, writer));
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
    let err = am_library::open_read_only(&path).unwrap_err();
    assert!(format!("{err:#}").contains("schema version 1"), "{err:#}");
    // Nothing was rebuilt: the version and the data are still there.
    assert_eq!(user_version(&path), 1);
    let c = rusqlite::Connection::open(&path).unwrap();
    let n: i64 = c.query_row("SELECT count(*) FROM songs", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1);
    drop(c);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_damaged_file_is_an_error_and_is_not_moved_aside() {
    let _g = serial();
    let d = dir("damaged");
    let path = d.join("library.db");
    std::fs::write(&path, b"this is not a database, just some bytes that are long enough to look like a header.......").unwrap();
    assert!(am_library::open_read_only(&path).is_err());
    assert!(path.exists(), "the file stays where it is");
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
    let mut lib = am_library::open_read_only(&path).unwrap();
    assert!(lib.sync(&FakeSource::default(), &mut |_| {}).is_err(), "an empty sync would have wiped it");
    drop(lib);
    assert_eq!(Library::open(&path).unwrap().song_count().unwrap(), 1);
    let _ = std::fs::remove_dir_all(&d);
}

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
    let t = Instant::now();
    let lib = am_library::open_read_only(&path).unwrap();
    let opened = t.elapsed();
    let mut times: Vec<Duration> = qs
        .iter()
        .map(|q| {
            let t = Instant::now();
            let _ = lib.search(q, 25).unwrap();
            t.elapsed()
        })
        .collect();
    times.sort();
    let p95 = times[times.len() * 95 / 100];
    println!("read-only open {opened:?}, search p95 {p95:?} over {} queries", qs.len());
    assert!(opened < Duration::from_millis(50), "open took {opened:?}");
    assert!(p95 < Duration::from_millis(10), "search p95 {p95:?}");
    drop(lib);
    let _ = std::fs::remove_dir_all(&d);
}
