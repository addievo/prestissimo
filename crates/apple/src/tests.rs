//! In-crate tests over synthetic fixtures shaped like the live responses (no real library data).

use crate::api::{artwork_url, check_id, lyrics_from_body, search_results};
use crate::client::{parse_retry_after, retry_wait, Shared};
use crate::models::{LyricLine, Song};
use crate::pages::{collect_pages, MAX_PLANNED_TOTAL, MAX_WORKERS};
use crate::ttml::{parse_time, parse_ttml};
use crate::wire::{albums_page, offset_param, playlists_page, songs_page, year_prefix, Page};
use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ---- fixtures ----------------------------------------------------------------------------------

/// One synthetic library song in the live shape (`/v1/me/library/songs`).
fn lib_song_json(i: usize) -> String {
    let explicit = if i % 2 == 0 { r#""contentRating":"explicit","# } else { "" };
    format!(
        r#"{{"id":"i.SyNtH{i:08}","type":"library-songs","href":"/v1/me/library/songs/i.SyNtH{i:08}","attributes":{{"albumName":"Synthetic Album {album} é","artistName":"Test Artist {artist}","artwork":{{"hasP3":false,"height":1200,"url":"https://is1-ssl.mzstatic.com/image/thumb/Music/v4/00/11/22/0011223344/{i:08}.jpg/{{w}}x{{h}}bb.jpg","width":1200}},{explicit}"discNumber":1,"durationInMillis":{dur},"genreNames":["Pop","Music"],"hasLyrics":true,"name":"Track {i:06} \"Quoted\"","playParams":{{"catalogId":"{cat}","id":"i.SyNtH{i:08}","isLibrary":true,"kind":"song","reporting":true,"reportingId":"{cat}"}},"releaseDate":"20{yy:02}-05-17","trackNumber":{track}}}}}"#,
        album = i / 12,
        artist = i / 40,
        dur = 120_000 + (i % 240) * 1000,
        cat = 1_400_000_000 + i,
        yy = i % 25,
        track = i % 12 + 1,
    )
}

/// One page of `n` synthetic library songs starting at `offset`, with `next` and `meta.total`.
fn lib_page_json(offset: usize, n: usize, total: usize) -> String {
    let items: Vec<String> = (offset..offset + n).map(lib_song_json).collect();
    let next = if offset + n < total {
        format!(r#""next":"/v1/me/library/songs?offset={}","#, offset + n)
    } else {
        String::new()
    };
    format!(r#"{{{next}"data":[{}],"meta":{{"total":{total}}}}}"#, items.join(","))
}

const SONG_PAGE: &str = r#"{
  "next": "/v1/me/library/songs?offset=100",
  "data": [
    {"id": "i.AAAA1111", "type": "library-songs", "href": "/v1/me/library/songs/i.AAAA1111",
     "attributes": {"albumName": "Album One", "artistName": "Artist One", "discNumber": 2,
       "artwork": {"hasP3": false, "height": 1400, "width": 1400,
                   "url": "https://is1-ssl.mzstatic.com/image/thumb/x/{w}x{h}bb.jpg"},
       "contentRating": "explicit", "durationInMillis": 215123, "genreNames": ["Alternative", "Music"],
       "hasLyrics": true, "name": "Song &amp; One é", "releaseDate": "2011-09-30", "trackNumber": 4,
       "playParams": {"id": "i.AAAA1111", "kind": "song", "isLibrary": true, "reporting": true,
                      "catalogId": "1440000001", "reportingId": "1440000001"}}},
    {"id": "i.BBBB2222", "type": "library-songs",
     "attributes": {"albumName": "Uploads", "artistName": "Me", "discNumber": 1, "durationInMillis": 180000,
       "artwork": {"height": 600, "width": 600, "url": "https://example.invalid/upload-art.jpg"},
       "genreNames": [], "name": "Home Recording", "trackNumber": 0,
       "playParams": {"id": "i.BBBB2222", "kind": "song", "isLibrary": true, "reporting": false}}},
    {"id": "i.CCCC3333", "type": "library-songs",
     "attributes": {"albumName": "Gone", "artistName": "Somebody", "discNumber": 1, "durationInMillis": 200000,
       "genreNames": ["Rock"], "name": "Unavailable", "trackNumber": 1}},
    {"id": "i.DDDD4444", "type": "library-songs",
     "attributes": {"albumName": "Old", "artistName": "Someone", "durationInMillis": 1000, "name": "Reporting Only",
       "genreNames": ["", "Jazz"], "contentRating": "clean", "dateAdded": "2020-01-02T03:04:05Z",
       "playParams": {"id": "i.DDDD4444", "kind": "song", "isLibrary": true, "reportingId": "1440000004"}}},
    {"id": "i.EEEE5555", "type": "library-music-videos",
     "attributes": {"name": "A Video", "artistName": "V", "durationInMillis": 1}}
  ],
  "meta": {"total": 1234}
}"#;

// ---- library song mapping ----------------------------------------------------------------------

#[test]
fn library_song_page_maps_every_field() {
    let p = songs_page(SONG_PAGE).unwrap();
    assert_eq!(p.next, Some(100));
    assert_eq!(p.total, Some(1234));
    assert_eq!(p.items.len(), 4, "the music video is skipped");
    assert_eq!(p.raw, 5, "but still counted as read");

    let s = &p.items[0];
    assert_eq!(
        *s,
        Song {
            catalog_id: Some("1440000001".into()),
            library_id: Some("i.AAAA1111".into()),
            name: "Song &amp; One \u{e9}".into(),
            artist: "Artist One".into(),
            album: "Album One".into(),
            album_artist: None,
            duration_ms: 215_123,
            track_number: Some(4),
            disc_number: Some(2),
            year: Some(2011),
            genre: Some("Alternative".into()),
            artwork: Some("https://is1-ssl.mzstatic.com/image/thumb/x/{w}x{h}bb.jpg".into()),
            explicit: true,
            date_added: None,
        }
    );

    // An upload: library id, no catalogue id, a plain artwork URL, track number 0 means none.
    let u = &p.items[1];
    assert_eq!(u.library_id.as_deref(), Some("i.BBBB2222"));
    assert_eq!(u.catalog_id, None);
    assert_eq!(u.artwork.as_deref(), Some("https://example.invalid/upload-art.jpg"));
    assert_eq!(u.track_number, None);
    assert_eq!(u.genre, None);
    assert_eq!(u.year, None);
    assert!(!u.explicit);

    // No playParams and no artwork at all: still a song, not playable from the catalogue.
    let g = &p.items[2];
    assert_eq!((g.catalog_id.as_deref(), g.library_id.as_deref()), (None, Some("i.CCCC3333")));
    assert_eq!(g.artwork, None);
    assert_eq!(g.genre.as_deref(), Some("Rock"));

    // Only a reportingId: not a catalogue id (live, it differs from catalogId on some songs and
    // never appears without it). Empty first genre is skipped.
    let r = &p.items[3];
    assert_eq!((r.catalog_id.as_deref(), r.library_id.as_deref()), (None, Some("i.DDDD4444")));
    assert_eq!(r.genre.as_deref(), Some("Jazz"));
    assert_eq!(r.disc_number, None);
    assert!(!r.explicit, "clean is not explicit");
    assert_eq!(r.date_added.as_deref(), Some("2020-01-02T03:04:05Z"));
}

#[test]
fn library_song_scalars_are_lenient() {
    let body = r#"{"data":[{"id":"i.X1","type":"library-songs","attributes":{
        "name": null, "artistName": 42, "albumName": "A", "durationInMillis": 215000.4,
        "trackNumber": "3", "discNumber": null, "genreNames": "Pop", "releaseDate": 1999,
        "contentRating": null, "artwork": null, "extra": {"deep": [1, {"x": null}]},
        "playParams": {"catalogId": 1440000009, "reporting": "yes"}}}]}"#;
    let p = songs_page(body).unwrap();
    assert_eq!(p.items.len(), 1);
    let s = &p.items[0];
    assert_eq!(s.name, "");
    assert_eq!(s.artist, "42");
    assert_eq!(s.duration_ms, 215_000);
    assert_eq!(s.track_number, Some(3));
    assert_eq!(s.disc_number, None);
    assert_eq!(s.genre.as_deref(), Some("Pop"));
    assert_eq!(s.year, Some(1999));
    assert_eq!(s.catalog_id.as_deref(), Some("1440000009"));
    assert_eq!(p.next, None);
    assert_eq!(p.total, None);
}

#[test]
fn a_structurally_bad_item_costs_only_that_item() {
    // playParams as a string does not fit the typed page: the page is re-read item by item.
    let body = format!(
        r#"{{"next":"/v1/me/library/songs?offset=300","data":[{},{{"id":"i.BAD","type":"library-songs","attributes":{{"name":"x","playParams":"oops"}}}},{}],"meta":{{"total":999}}}}"#,
        lib_song_json(1),
        lib_song_json(2)
    );
    let p = songs_page(&body).unwrap();
    assert_eq!(p.items.iter().map(|s| s.library_id.clone().unwrap()).collect::<Vec<_>>(), ["i.SyNtH00000001", "i.SyNtH00000002"]);
    assert_eq!((p.next, p.total, p.raw), (Some(300), Some(999), 3));
}

#[test]
fn odd_pages_do_not_panic() {
    assert!(songs_page("not json").is_err());
    assert!(songs_page("").is_err());
    for body in ["{}", "[]", "42", "null", r#"{"data":null}"#, r#"{"data":{"a":1}}"#, r#"{"data":[1,"x",null,[]]}"#] {
        let p = songs_page(body).unwrap();
        assert!(p.items.is_empty(), "{body}");
    }
    assert_eq!(songs_page(r#"{"data":[1,"x",null,[]]}"#).unwrap().raw, 4, "unmappable items are still read");
    assert_eq!(songs_page(r#"{"data":[]}"#).unwrap().raw, 0);
}

#[test]
fn catalogue_songs_without_play_params_are_not_playable() {
    // Catalogue playlist tracks (and recent tracks) in the live shape: a song that cannot be
    // played in this storefront has no playParams, and must not look playable.
    let body = r#"{"data":[
      {"id":"1700000001","type":"songs","attributes":{"name":"Playable","artistName":"A","albumName":"B",
        "durationInMillis":1000,"playParams":{"id":"1700000001","kind":"song"}}},
      {"id":"1700000002","type":"songs","attributes":{"name":"Greyed Out","artistName":"A","albumName":"B",
        "durationInMillis":1000}},
      {"id":"1700000003","type":"songs","attributes":{"name":"Null Params","playParams":null}},
      {"id":"1700000004","type":"songs"},
      {"id":"1700000005","type":"music-videos","attributes":{"name":"Video","playParams":{"id":"1700000005","kind":"musicVideo"}}}
    ]}"#;
    let p = songs_page(body).unwrap();
    let ids: Vec<_> = p.items.iter().map(|s| (s.name.as_str(), s.catalog_id.as_deref())).collect();
    assert_eq!(ids, [("Playable", Some("1700000001")), ("Greyed Out", None), ("Null Params", None), ("", None)]);
    assert!(p.items.iter().all(|s| s.library_id.is_none()));
    assert_eq!(p.raw, 5);

    let search = r#"{"results":{"songs":{"data":[
      {"id":"1700000010","type":"songs","attributes":{"name":"Yes","playParams":{"id":"1700000010","kind":"song"}}},
      {"id":"1700000011","type":"songs","attributes":{"name":"No"}}]}}}"#;
    let r = search_results(search).unwrap();
    assert_eq!(r.songs.iter().map(|s| s.catalog_id.as_deref()).collect::<Vec<_>>(), [Some("1700000010"), None]);
}

#[test]
fn album_tracks_map_in_album_order_without_videos() {
    // A page of `/v1/catalog/{sf}/albums/{id}/tracks` in the live shape (what `album_tracks`
    // reads): songs in disc and track order, a music video among them, one song not playable in
    // this storefront.
    let body = r#"{"data":[
      {"id":"1600000301","type":"songs","attributes":{"name":"Opener","artistName":"Duo","albumName":"Record",
        "durationInMillis":201000,"trackNumber":1,"discNumber":1,"playParams":{"id":"1600000301","kind":"song"}}},
      {"id":"1600000302","type":"music-videos","attributes":{"name":"Opener (Video)",
        "playParams":{"id":"1600000302","kind":"musicVideo"}}},
      {"id":"1600000303","type":"songs","attributes":{"name":"Closer","artistName":"Duo","albumName":"Record",
        "durationInMillis":180000,"trackNumber":2,"discNumber":1}}
    ],"next":"/v1/catalog/xx/albums/1600000100/tracks?offset=100"}"#;
    let p = songs_page(body).unwrap();
    let got: Vec<_> = p.items.iter().map(|s| (s.name.as_str(), s.catalog_id.as_deref(), s.track_number)).collect();
    assert_eq!(got, [("Opener", Some("1600000301"), Some(1)), ("Closer", None, Some(2))]);
    assert!(p.items.iter().all(|s| s.library_id.is_none() && s.album == "Record"));
    assert_eq!((p.raw, p.next), (3, Some(100)));
    // The album id goes into the URL path: only an Apple id shape is accepted.
    assert!(check_id("1600000100").is_ok() && check_id("../1600000100").is_err());
}

#[test]
fn ids_that_could_become_path_segments_are_rejected() {
    for ok in ["i.AAAA1111", "p.AbC123", "pl.u-xYz_09", "pl.0123456789abcdef", "1440000001", "a", "-.a"] {
        assert_eq!(check_id(ok).unwrap(), ok);
    }
    let long = "a".repeat(129);
    for bad in ["", ".", "..", "...", "-", "_", ".-_", "a/b", "../x", "a?b", "a b", "a%2e", "\u{e9}", long.as_str()] {
        assert!(check_id(bad).is_err(), "{bad:?}");
    }
    assert!(check_id(&"a".repeat(128)).is_ok());
}

// ---- retries -----------------------------------------------------------------------------------

#[test]
fn throttling_and_server_errors_back_off() {
    let ms = |m: u64| Some(Duration::from_millis(m));
    // 429: Retry-After (bounded to 1..=10 s), else 1, 2, 4 s; three retries.
    assert_eq!(retry_wait(Some(429), 1, Some(3)), ms(3_000));
    assert_eq!(retry_wait(Some(429), 2, Some(60)), ms(10_000));
    assert_eq!(retry_wait(Some(429), 1, Some(0)), ms(1_000));
    assert_eq!((1..=4).map(|a| retry_wait(Some(429), a, None)).collect::<Vec<_>>(), [ms(1_000), ms(2_000), ms(4_000), None]);
    // 5xx and transport errors: 0.5 s, then 1 s, then give up.
    for status in [None, Some(500), Some(503)] {
        assert_eq!((1..=3).map(|a| retry_wait(status, a, Some(5))).collect::<Vec<_>>(), [ms(500), ms(1_000), None], "{status:?}");
    }
    for status in [200, 204, 400, 401, 403, 404] {
        assert_eq!(retry_wait(Some(status), 1, Some(1)), None, "{status}");
    }
    assert_eq!(parse_retry_after(" 7 "), Some(7));
    assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    assert_eq!(parse_retry_after("-1"), None);
}

#[test]
fn a_throttle_pause_holds_back_every_clone() {
    let shared = std::sync::Arc::new(Shared::new());
    let started = Instant::now();
    shared.wait_out_pause();
    assert!(started.elapsed() < Duration::from_millis(20), "no pause: no wait");

    shared.pause_for(Duration::from_millis(120));
    shared.pause_for(Duration::from_millis(10)); // a shorter pause does not cut the longer one
    let other = std::sync::Arc::clone(&shared);
    let started = Instant::now();
    let waiter = std::thread::spawn(move || {
        other.wait_out_pause();
        started.elapsed()
    });
    shared.wait_out_pause();
    let mine = started.elapsed();
    let theirs = waiter.join().unwrap();
    for t in [mine, theirs] {
        assert!(t >= Duration::from_millis(100) && t < Duration::from_millis(1_000), "waited {t:?}");
    }
}

#[test]
fn next_offset_and_year_parsing() {
    assert_eq!(offset_param("/v1/me/library/songs?offset=100"), Some(100));
    assert_eq!(offset_param("/v1/catalog/xx/search?offset=5&term=a+b&types=songs"), Some(5));
    assert_eq!(offset_param("/v1/x?limit=10&offset=200&y=1"), Some(200));
    assert_eq!(offset_param("/v1/x?limit=10"), None);
    assert_eq!(offset_param("/v1/x"), None);
    assert_eq!(offset_param("/v1/x?offset=abc"), None);
    assert_eq!(year_prefix("2019-05-17"), Some(2019));
    assert_eq!(year_prefix("1987"), Some(1987));
    assert_eq!(year_prefix("0000-01-01"), None);
    assert_eq!(year_prefix("20190"), None);
    assert_eq!(year_prefix("19"), None);
    assert_eq!(year_prefix("é2019"), None);
}

// ---- albums and playlists ----------------------------------------------------------------------

#[test]
fn library_albums_map_with_related_catalog_id() {
    let body = r#"{"next":"/v1/me/library/albums?offset=100","meta":{"total":586},"data":[
      {"id":"l.AAA","type":"library-albums","href":"/v1/me/library/albums/l.AAA",
       "attributes":{"artistName":"Band","name":"First","dateAdded":"2021-03-04T05:06:07Z","genreNames":["Rock"],
         "releaseDate":"2004-10-05","trackCount":12,
         "artwork":{"hasP3":false,"height":1200,"width":1200,"url":"https://a.example/{w}x{h}bb.jpg"},
         "playParams":{"id":"l.AAA","isLibrary":true,"kind":"album"}},
       "relationships":{"catalog":{"href":"/v1/me/library/albums/l.AAA/catalog",
         "data":[{"id":"1500000001","type":"albums","href":"/v1/catalog/xx/albums/1500000001"}]}}},
      {"id":"l.BBB","type":"library-albums",
       "attributes":{"artistName":"Me","name":"Uploads","dateAdded":"2022-01-01T00:00:00Z","trackCount":3,
         "playParams":{"id":"l.BBB","isLibrary":true,"kind":"album"}},
       "relationships":{"catalog":{"href":"/x","data":[]}}}
    ]}"#;
    let p = albums_page(body).unwrap();
    assert_eq!((p.next, p.total), (Some(100), Some(586)));
    let a = &p.items[0];
    assert_eq!(a.library_id.as_deref(), Some("l.AAA"));
    assert_eq!(a.catalog_id.as_deref(), Some("1500000001"));
    assert_eq!((a.name.as_str(), a.artist.as_str()), ("First", "Band"));
    assert_eq!((a.year, a.track_count), (Some(2004), Some(12)));
    assert_eq!(a.artwork.as_deref(), Some("https://a.example/{w}x{h}bb.jpg"));
    assert_eq!(a.date_added.as_deref(), Some("2021-03-04T05:06:07Z"));
    let b = &p.items[1];
    assert_eq!((b.catalog_id.as_deref(), b.library_id.as_deref()), (None, Some("l.BBB")));
    assert_eq!((b.year, b.artwork.as_deref()), (None, None));
}

#[test]
fn library_playlists_map() {
    let body = r#"{"meta":{"total":3},"data":[
      {"id":"p.MINE","type":"library-playlists","attributes":{"name":"Mine","canEdit":true,"canDelete":true,
        "dateAdded":"2020-01-01T00:00:00Z","lastModifiedDate":"2024-02-03T04:05:06Z","isPublic":true,
        "hasCatalog":true,"hasCollaboration":false,"description":{"standard":"My mix"},
        "artwork":{"url":"https://p.example/{w}x{h}cc.jpg","width":0,"height":0,"hasP3":false},
        "playParams":{"id":"p.MINE","kind":"playlist","isLibrary":true,"globalId":"pl.u-SHARED1","versionHash":"abc"}}},
      {"id":"p.ADDED","type":"library-playlists","attributes":{"name":"Editorial Added","canEdit":false,
        "lastModifiedDate":"2024-05-06T00:00:00Z","description":{"short":"Short only"},
        "playParams":{"id":"p.ADDED","kind":"playlist","isLibrary":true,"globalId":"pl.0123456789abcdef"}}},
      {"id":"p.EMPTY","type":"library-playlists","attributes":{"name":"Bare","canEdit":true,
        "playParams":{"id":"p.EMPTY","kind":"playlist","isLibrary":true}}}
    ]}"#;
    let p = playlists_page(body).unwrap();
    assert_eq!((p.next, p.total), (None, Some(3)));
    let m = &p.items[0];
    assert_eq!((m.library_id.as_deref(), m.catalog_id.as_deref()), (Some("p.MINE"), Some("pl.u-SHARED1")));
    assert_eq!(m.name, "Mine");
    assert_eq!(m.description.as_deref(), Some("My mix"));
    assert_eq!(m.artwork.as_deref(), Some("https://p.example/{w}x{h}cc.jpg"));
    assert_eq!(m.last_modified.as_deref(), Some("2024-02-03T04:05:06Z"));
    assert!(m.can_edit);
    assert_eq!((m.curator.as_deref(), m.track_count), (None, None));
    let e = &p.items[1];
    assert_eq!(e.catalog_id.as_deref(), Some("pl.0123456789abcdef"));
    assert_eq!(e.description.as_deref(), Some("Short only"));
    assert!(!e.can_edit);
    let b = &p.items[2];
    assert_eq!((b.catalog_id.as_deref(), b.description.as_deref(), b.artwork.as_deref()), (None, None, None));
}

// ---- search ------------------------------------------------------------------------------------

const SEARCH: &str = r#"{"meta":{"results":{"order":["songs","albums","artists","playlists"]}},"results":{
  "songs":{"href":"/v1/catalog/xx/search?limit=2&term=t&types=songs","next":"/v1/catalog/xx/search?offset=2&term=t&types=songs","data":[
    {"id":"1600000001","type":"songs","href":"/v1/catalog/xx/songs/1600000001","attributes":{
      "albumArtistName":"Various Artists","albumName":"Compilation","artistName":"Singer","composerName":"Writer",
      "artwork":{"bgColor":"000000","hasP3":false,"height":3000,"width":3000,"textColor1":"ffffff",
                 "url":"https://s.example/{w}x{h}bb.jpg"},
      "audioLocale":"en-US","audioTraits":["lossless","lossy-stereo"],"discNumber":1,"durationInMillis":245000,
      "genreNames":["Electronic","Music"],"hasLyrics":true,"hasTimeSyncedLyrics":true,"isrc":"XX0000000001",
      "name":"Catalogue Song","contentRating":"explicit",
      "playParams":{"id":"1600000001","kind":"song"},"previews":[{"url":"https://p.example/a.m4a"}],
      "releaseDate":"2001-03-12","trackNumber":3,"url":"https://music.apple.com/xx/song/1600000001"}}]},
  "albums":{"href":"/x","data":[
    {"id":"1600000100","type":"albums","attributes":{"artistName":"Duo","name":"Record","releaseDate":"2013-05-17",
      "trackCount":13,"artwork":{"url":"https://s.example/a/{w}x{h}bb.jpg"},"copyright":"c","isSingle":false,
      "editorialNotes":{"short":"s","standard":"long"},"playParams":{"id":"1600000100","kind":"album"}}}]},
  "artists":{"href":"/x","data":[
    {"id":"1600000200","type":"artists","attributes":{"name":"Duo","genreNames":["Electronic"],
      "artwork":{"url":"https://s.example/ar/{w}x{h}{c}.{f}","defaultCropCode":"sr"},"url":"https://x"},
     "relationships":{"albums":{"href":"/x","next":"/y","data":[{"id":"1","type":"albums","href":"/z"}]}}}]},
  "playlists":{"href":"/x","data":[
    {"id":"pl.0123456789abcdef0123456789abcdef","type":"playlists","attributes":{"name":"Essentials",
      "curatorName":"Apple Music","lastModifiedDate":"2024-01-01T00:00:00Z","isChart":false,"playlistType":"editorial",
      "description":{"standard":"The essential tracks."},"artwork":{"url":"https://s.example/pl/{w}x{h}cc.jpg"},
      "playParams":{"id":"pl.0123456789abcdef0123456789abcdef","kind":"playlist","versionHash":"h"}}}]}
}}"#;

#[test]
fn search_maps_all_four_types() {
    let r = search_results(SEARCH).unwrap();
    assert_eq!(r.songs.len(), 1);
    let s = &r.songs[0];
    assert_eq!((s.catalog_id.as_deref(), s.library_id.as_deref()), (Some("1600000001"), None));
    assert_eq!((s.name.as_str(), s.artist.as_str(), s.album.as_str()), ("Catalogue Song", "Singer", "Compilation"));
    assert_eq!(s.album_artist.as_deref(), Some("Various Artists"));
    assert_eq!((s.duration_ms, s.track_number, s.disc_number, s.year), (245_000, Some(3), Some(1), Some(2001)));
    assert_eq!(s.genre.as_deref(), Some("Electronic"));
    assert!(s.explicit);

    let a = &r.albums[0];
    assert_eq!((a.catalog_id.as_deref(), a.library_id.as_deref()), (Some("1600000100"), None));
    assert_eq!((a.name.as_str(), a.artist.as_str(), a.year, a.track_count), ("Record", "Duo", Some(2013), Some(13)));

    let ar = &r.artists[0];
    assert_eq!((ar.catalog_id.as_deref(), ar.name.as_str()), (Some("1600000200"), "Duo"));
    assert_eq!(ar.artwork.as_deref(), Some("https://s.example/ar/{w}x{h}{c}.{f}"));

    let p = &r.playlists[0];
    assert_eq!(p.catalog_id.as_deref(), Some("pl.0123456789abcdef0123456789abcdef"));
    assert_eq!(p.library_id, None);
    assert_eq!(p.curator.as_deref(), Some("Apple Music"));
    assert_eq!(p.description.as_deref(), Some("The essential tracks."));
    assert!(!p.can_edit);
}

#[test]
fn search_with_missing_types_is_empty_not_an_error() {
    let r = search_results(r#"{"results":{"songs":{"data":[]}}}"#).unwrap();
    assert!(r.songs.is_empty() && r.albums.is_empty() && r.artists.is_empty() && r.playlists.is_empty());
    let r = search_results(r#"{"results":{}}"#).unwrap();
    assert!(r.songs.is_empty());
    let r = search_results(r#"[]"#).unwrap();
    assert!(r.songs.is_empty());
    assert!(search_results("<html>").is_err());
}

// ---- artwork -----------------------------------------------------------------------------------

#[test]
fn artwork_url_fills_placeholders() {
    assert_eq!(artwork_url("https://a/x/{w}x{h}bb.jpg", 300), "https://a/x/300x300bb.jpg");
    assert_eq!(artwork_url("https://a/x/{w}x{h}{c}.{f}", 64), "https://a/x/64x64bb.jpg");
    assert_eq!(artwork_url("https://a/plain.jpg", 64), "https://a/plain.jpg");
    assert_eq!(artwork_url("https://a/{x}/{w}", 1), "https://a/{x}/1");
    assert_eq!(artwork_url("{", 1), "{");
    assert_eq!(artwork_url("{w", 1), "{w");
    assert_eq!(artwork_url("", 1), "");
    assert_eq!(artwork_url("é{w}é{h}", 2), "é2é2");
}

// ---- TTML --------------------------------------------------------------------------------------

const TTML_LINES: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:itunes="http://music.apple.com/lyric-ttml-internal" xmlns:ttm="http://www.w3.org/ns/ttml#metadata" itunes:timing="Line" xml:lang="en"><head><metadata><ttm:agent type="person" xml:id="v1"><ttm:name type="full">Some Singer</ttm:name></ttm:agent><iTunesMetadata xmlns="http://music.apple.com/lyric-ttml-internal" leadingSilence="0.040"><translations/><songwriters><songwriter>Writer One</songwriter></songwriters></iTunesMetadata></metadata></head><body dur="5:37.562"><div begin="26.491" end="1:01.064" itunes:songPart="Verse"><p begin="26.491" end="30.411" itunes:key="L1" ttm:agent="v1">First line here</p><p begin="30.760" end="35.010" itunes:key="L2" ttm:agent="v1">Rock &amp; roll &lt;3 &#233;&#x00E9; it&apos;s</p></div><div begin="1:01.064" end="1:10"><p begin="1:01.064" end="62.5s" itunes:key="L3">Third
   line,   spaced</p><p begin="00:01:05.5" dur="2.25">Fourth</p><p begin="1:08" end="1:10"></p></div></body></tt>"#;

#[test]
fn ttml_line_timing() {
    let lines = parse_ttml(TTML_LINES);
    let l = |s: u32, e: u32, t: &str| LyricLine { start_ms: Some(s), end_ms: Some(e), text: t.into() };
    assert_eq!(
        lines,
        vec![
            l(26_491, 30_411, "First line here"),
            l(30_760, 35_010, "Rock & roll <3 \u{e9}\u{e9} it's"),
            l(61_064, 62_500, "Third line, spaced"),
            l(65_500, 67_750, "Fourth"),
        ],
        "head metadata is ignored, the empty line is dropped"
    );
}

#[test]
fn ttml_word_timing() {
    let doc = r#"<tt itunes:timing="Word"><body><div>
<p begin="10.000" end="12.500" itunes:key="L1"><span begin="10.000" end="10.400">Hel</span><span begin="10.400" end="10.900">lo</span> <span begin="11.000" end="12.500">world</span></p><p itunes:key="L2"><span begin="13.250" end="13.900">No</span> <span begin="14.000" end="15.100">times</span> <span ttm:role="x-bg"><span begin="15.200" end="16.000">(ooh)</span></span></p><tt:p begin="17s" end="18s">Prefixed<br/>break</tt:p>
</div></body></tt>"#;
    let lines = parse_ttml(doc);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], LyricLine { start_ms: Some(10_000), end_ms: Some(12_500), text: "Hello world".into() });
    assert_eq!(
        lines[1],
        LyricLine { start_ms: Some(13_250), end_ms: Some(16_000), text: "No times (ooh)".into() },
        "a <p> without times takes them from its word spans"
    );
    assert_eq!(lines[2], LyricLine { start_ms: Some(17_000), end_ms: Some(18_000), text: "Prefixed break".into() });
}

#[test]
fn ttml_plain_lyrics_have_no_times() {
    let doc = r#"<tt xmlns="http://www.w3.org/ns/ttml" itunes:timing="None"><body><div><p>Line one</p><p>Line two</p></div><div><p>Line three</p></div></body></tt>"#;
    let lines = parse_ttml(doc);
    assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["Line one", "Line two", "Line three"]);
    assert!(lines.iter().all(|l| l.start_ms.is_none() && l.end_ms.is_none()));
}

#[test]
fn ttml_time_formats() {
    let ok = [
        ("1:02.345", 62_345),
        ("62.345s", 62_345),
        ("00:01:02.345", 62_345),
        ("62.345", 62_345),
        ("62", 62_000),
        ("62.3", 62_300),
        ("62.3459", 62_345),
        (".5", 500),
        ("1500ms", 1_500),
        ("2.5m", 150_000),
        ("1h", 3_600_000),
        (" 1:00 ", 60_000),
        ("1:02:03", 3_723_000),
    ];
    for (s, ms) in ok {
        assert_eq!(parse_time(s), Some(ms), "{s}");
    }
    for s in ["", "abc", "1:2:3:4", "-1", "1e3", "1:-2", ":5", "1..2", "s", "ms", "99999999999999", "1:99999999999", "5000000h", "1,5"] {
        assert_eq!(parse_time(s), None, "{s:?}");
    }
}

#[test]
fn ttml_malformed_input_does_not_panic() {
    let nasty = [
        "",
        "<",
        ">",
        "<<<>>>",
        "<p",
        "<p begin=",
        "<p begin=\"1.0",
        "<p begin=\"1.0\">unterminated",
        "<p begin=\"1.0\">a<p begin=\"2.0\">b",
        "</p></p></p>",
        "<!-- never closed",
        "<![CDATA[ never closed",
        "<?xml version=\"1.0\"",
        "<p begin='1.5' end=\"x>y\">quoted > inside</p>",
        "<p begin=\"9999999999999\">big</p>",
        "<p begin=1.0 end=2.0>unquoted</p>",
        "<p begin>noval</p><p =\"1\">x</p>",
        "<p>&amp</p><p>&#xZZ;</p><p>&#99999999;</p><p>&;</p><p>&#x;</p><p>&é;</p>",
        "<p>\u{1F600}<span begin=\"\u{e9}\">\u{e9}</span></p>",
        "\u{0}\u{1}<p>\u{FFFF}</p>",
    ];
    for doc in nasty {
        let _ = parse_ttml(doc);
    }
    // Every truncation of a real-shaped document, at every char boundary.
    let doc = format!("{TTML_LINES}<p begin=\"1:00\">caf\u{e9} \u{1F600} &amp; <![CDATA[<raw>]]><!-- c --></p>");
    for (i, _) in doc.char_indices() {
        let _ = parse_ttml(&doc[..i]);
    }
    assert_eq!(parse_ttml("<p begin=\"1.0\">a<p begin=\"2.0\">b").len(), 2);
    assert_eq!(parse_ttml("<p begin=\"1.0\">unterminated")[0].text, "unterminated");
    assert_eq!(parse_ttml("<p begin='1.5' end=\"x>y\">quoted > inside</p>")[0].text, "quoted > inside");
    assert_eq!(parse_ttml("<p begin=1.0 end=2.0>unquoted</p>")[0].start_ms, Some(1000));
    assert_eq!(parse_ttml("<p><![CDATA[a<b&amp;]]></p>")[0].text, "a<b&amp;");
    assert_eq!(parse_ttml("<p>&amp</p>")[0].text, "&amp");
}

#[test]
fn lyrics_body_extraction() {
    let body = serde_json::json!({"data": [{"id": "1", "type": "lyrics", "attributes": {
        "ttml": "<tt><body><p begin=\"1.0\" end=\"2.0\">x</p></body></tt>",
        "playParams": {"id": "abc", "kind": "lyric", "catalogId": "1", "displayType": 2}}}]})
    .to_string();
    assert_eq!(lyrics_from_body(&body).unwrap(), vec![LyricLine { start_ms: Some(1000), end_ms: Some(2000), text: "x".into() }]);
    let loc = r#"{"data":[{"attributes":{"ttmlLocalizations":"<tt><p>plain</p></tt>"}}]}"#;
    assert_eq!(lyrics_from_body(loc).unwrap()[0].start_ms, None);
    assert!(lyrics_from_body(r#"{"data":[]}"#).unwrap().is_empty());
    assert!(lyrics_from_body(r#"{"data":[{"attributes":{"ttml":5}}]}"#).unwrap().is_empty());
    assert!(lyrics_from_body("{").is_err());
}

// ---- concurrent pagination ---------------------------------------------------------------------

/// A fake paginated collection of `real_total` numbers, `stride` per page, reported `reported_total`.
fn number_page(offset: usize, stride: usize, real_total: usize, reported_total: Option<usize>) -> Page<usize> {
    let end = (offset + stride).min(real_total);
    let items: Vec<usize> = (offset.min(end)..end).collect();
    Page { raw: items.len(), items, next: (end < real_total).then_some(end), total: reported_total }
}

#[test]
fn pages_arrive_in_order_with_progress_and_at_most_four_in_flight() {
    let (stride, total) = (100, 4_050);
    let in_flight = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let fetch = |offset: usize| -> Result<Page<usize>> {
        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        // Later pages answer faster, so completion order differs from page order.
        std::thread::sleep(Duration::from_millis(25 - (offset / stride % 5) as u64 * 4));
        in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(number_page(offset, stride, total, Some(total)))
    };
    let mut seen = Vec::new();
    let started = Instant::now();
    let all = collect_pages(&fetch, None, &mut |f, t| seen.push((f, t))).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(all, (0..total).collect::<Vec<_>>());
    assert_eq!(seen.len(), 41);
    assert_eq!(*seen.last().unwrap(), (total, Some(total)));
    assert!(seen.windows(2).all(|w| w[0].0 < w[1].0), "progress only grows");
    assert!(peak.load(Ordering::SeqCst) <= MAX_WORKERS, "peak {}", peak.load(Ordering::SeqCst));
    assert!(peak.load(Ordering::SeqCst) >= 2, "pages were fetched concurrently");
    // 41 pages of ~17 ms each: ~0.7 s one at a time, ~0.2 s four at a time.
    println!("41 pages x ~17 ms with {MAX_WORKERS} workers: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(500), "concurrent fetch took {elapsed:?}");
}

#[test]
fn speculative_first_pages_are_used_and_each_page_is_read_once() {
    let (stride, total) = (100, 4_050);
    let calls = Mutex::new(Vec::new());
    let page0_done = std::sync::atomic::AtomicBool::new(false);
    let started_alongside_page0 = AtomicUsize::new(0);
    let fetch = |offset: usize| -> Result<Page<usize>> {
        calls.lock().unwrap().push(offset);
        if offset == 0 {
            // Page 0 is slow: the speculative pages are requested while it loads.
            std::thread::sleep(Duration::from_millis(60));
            page0_done.store(true, Ordering::SeqCst);
        } else {
            if !page0_done.load(Ordering::SeqCst) {
                started_alongside_page0.fetch_add(1, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(number_page(offset, stride, total, Some(total)))
    };
    let mut seen = Vec::new();
    let all = collect_pages(&fetch, Some(stride), &mut |f, t| seen.push((f, t))).unwrap();
    assert_eq!(all, (0..total).collect::<Vec<_>>());
    let mut calls = calls.into_inner().unwrap();
    calls.sort_unstable();
    assert_eq!(calls, (0..41).map(|i| i * stride).collect::<Vec<_>>(), "every page read exactly once");
    assert_eq!(seen.len(), 41);
    assert_eq!(*seen.last().unwrap(), (total, Some(total)));
    // All three normally; a heavily loaded machine may start a worker thread late.
    let alongside = started_alongside_page0.load(Ordering::SeqCst);
    assert!((2..MAX_WORKERS).contains(&alongside), "{alongside} pages loaded alongside page 0");
}

#[test]
fn speculation_on_a_small_or_differently_paged_collection_is_harmless() {
    // 50 items: the three speculative pages are past the end and are discarded.
    let calls = Mutex::new(Vec::new());
    let fetch = |offset: usize| -> Result<Page<usize>> {
        calls.lock().unwrap().push(offset);
        Ok(number_page(offset, 100, 50, Some(50)))
    };
    let mut last = (0, None);
    assert_eq!(collect_pages(&fetch, Some(100), &mut |f, t| last = (f, t)).unwrap(), (0..50).collect::<Vec<_>>());
    assert_eq!(last, (50, Some(50)));
    // At most the three speculative pages are wasted (fewer when page 0 answers before a
    // worker has taken its offset).
    let mut calls = calls.into_inner().unwrap();
    calls.sort_unstable();
    assert_eq!(calls[0], 0);
    assert!(calls.len() <= 4 && calls[1..].iter().all(|o| [100, 200, 300].contains(o)), "{calls:?}");

    // The server pages by 30, not the guessed 100: speculative pages are ignored, none is lost.
    let calls = Mutex::new(Vec::new());
    let fetch = |offset: usize| -> Result<Page<usize>> {
        calls.lock().unwrap().push(offset);
        Ok(number_page(offset, 30, 1_000, Some(1_000)))
    };
    let mut last = (0, None);
    assert_eq!(collect_pages(&fetch, Some(100), &mut |f, t| last = (f, t)).unwrap(), (0..1_000).collect::<Vec<_>>());
    assert_eq!(last, (1_000, Some(1_000)), "a speculative page that lines up is not counted twice");
    let calls = calls.into_inner().unwrap();
    for o in (0..1_000).step_by(30) {
        // 300 (speculated as 3 x 100) lines up with page 10: it is read again as planned.
        let want = if o == 300 { 2 } else { 1 };
        assert_eq!(calls.iter().filter(|&&c| c == o).count(), want, "offset {o}");
    }
    assert_eq!(calls.len(), 34 + 3, "34 pages plus 3 speculative requests");
    // A failing speculative page that the plan does not need is not an error.
    let fetch = |offset: usize| -> Result<Page<usize>> {
        if offset >= 100 {
            return Err(anyhow!("HTTP 500"));
        }
        Ok(number_page(offset, 100, 80, Some(80)))
    };
    assert_eq!(collect_pages(&fetch, Some(100), &mut |_, _| {}).unwrap().len(), 80);
}

#[test]
fn pages_of_skipped_items_do_not_end_the_collection() {
    // Every third page holds only music videos: mapped to nothing, but not the end.
    let videos = |offset: usize| offset / 10 % 3 == 1;
    let page = |offset: usize, total: Option<usize>| -> Page<usize> {
        let mut p = number_page(offset, 10, 95, total);
        if videos(offset) {
            p.items.clear();
        }
        p
    };
    let want: Vec<usize> = (0..95).filter(|&i| !videos(i / 10 * 10)).collect();
    // Without a total (sequential walk) and with one (planned pages).
    for total in [None, Some(95)] {
        let mut last = (0, None);
        let all = collect_pages(&|o| Ok(page(o, total)), None, &mut |f, t| last = (f, t)).unwrap();
        assert_eq!(all, want, "total {total:?}");
        assert_eq!(last.0, 95, "progress counts every item read, skipped or not");
    }
    // A grown collection: the tail past the reported total also walks over a page of videos.
    let grown = |offset: usize| -> Result<Page<usize>> {
        let mut p = number_page(offset, 10, 95, Some(20));
        if videos(offset) {
            p.items.clear();
        }
        Ok(p)
    };
    assert_eq!(collect_pages(&grown, None, &mut |_, _| {}).unwrap(), want);
}

#[test]
fn a_failed_page_fails_the_collection() {
    let fetch = |offset: usize| -> Result<Page<usize>> {
        if offset == 700 {
            return Err(anyhow!("HTTP 500"));
        }
        Ok(number_page(offset, 100, 2_000, Some(2_000)))
    };
    let err = collect_pages(&fetch, None, &mut |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("HTTP 500"));
    let err = collect_pages(&fetch, Some(100), &mut |_, _| {}).unwrap_err();
    assert!(err.to_string().contains("HTTP 500"));
    let page0_fails = |_: usize| -> Result<Page<usize>> { Err(anyhow!("HTTP 503")) };
    assert!(collect_pages(&page0_fails, Some(100), &mut |_, _| {}).unwrap_err().to_string().contains("HTTP 503"));
}

#[test]
fn a_grown_collection_is_followed_past_the_reported_total() {
    // The total said 250 when the first page was read; 320 items exist by the time the last
    // planned page is read, so its `next` link is followed.
    let fetch = |offset: usize| -> Result<Page<usize>> { Ok(number_page(offset, 100, 320, Some(250))) };
    for guess in [None, Some(100)] {
        let mut last = (0, None);
        let all = collect_pages(&fetch, guess, &mut |f, t| last = (f, t)).unwrap();
        assert_eq!(all, (0..320).collect::<Vec<_>>());
        assert_eq!(last, (320, Some(320)));
    }
}

#[test]
fn without_a_total_next_links_are_followed() {
    let calls = Mutex::new(Vec::new());
    let fetch = |offset: usize| -> Result<Page<usize>> {
        calls.lock().unwrap().push(offset);
        Ok(number_page(offset, 30, 95, None))
    };
    let all = collect_pages(&fetch, None, &mut |_, t| assert_eq!(t, None)).unwrap();
    assert_eq!(all, (0..95).collect::<Vec<_>>());
    assert_eq!(*calls.lock().unwrap(), [0, 30, 60, 90]);
    let empty = collect_pages(&|_| Ok(Page::<usize>::empty()), None, &mut |_, _| {}).unwrap();
    assert!(empty.is_empty());
}

#[test]
fn a_shrunk_collection_ends_early() {
    // Reported 1000, only 430 exist: the planned pages past the end come back empty.
    let fetch = |offset: usize| -> Result<Page<usize>> { Ok(number_page(offset, 100, 430, Some(1000))) };
    let mut last = (0, None);
    let all = collect_pages(&fetch, None, &mut |f, t| last = (f, t)).unwrap();
    assert_eq!(all, (0..430).collect::<Vec<_>>());
    assert_eq!(last, (430, Some(430)), "the last progress call reports the real count");
    // Exactly full pages and no `next` on the last one: the empty page after it ends the read.
    let fetch = |offset: usize| -> Result<Page<usize>> { Ok(number_page(offset, 100, 400, Some(1000))) };
    assert_eq!(collect_pages(&fetch, Some(100), &mut |_, _| {}).unwrap(), (0..400).collect::<Vec<_>>());
}

#[test]
fn an_inflated_total_stops_after_the_real_end() {
    // A total of 150,000 (1,499 planned pages) on a 250-item collection: reading stops within a
    // few requests of the real end instead of walking every planned offset.
    let calls = AtomicUsize::new(0);
    let fetch = |offset: usize| -> Result<Page<usize>> {
        calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(2));
        Ok(number_page(offset, 100, 250, Some(150_000)))
    };
    let started = Instant::now();
    let mut last = (0, None);
    let all = collect_pages(&fetch, Some(100), &mut |f, t| last = (f, t)).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(all, (0..250).collect::<Vec<_>>());
    assert_eq!(last, (250, Some(250)));
    let n = calls.load(Ordering::SeqCst);
    assert!(n <= 3 + 2 * MAX_WORKERS, "{n} requests for 3 pages");
    assert!(elapsed < Duration::from_millis(500), "took {elapsed:?}");

    // Beyond MAX_PLANNED_TOTAL the total is not trusted at all: `next` links are followed.
    let calls = Mutex::new(Vec::new());
    let fetch = |offset: usize| -> Result<Page<usize>> {
        calls.lock().unwrap().push(offset);
        Ok(number_page(offset, 100, 250, Some(MAX_PLANNED_TOTAL + 1)))
    };
    assert_eq!(collect_pages(&fetch, None, &mut |_, _| {}).unwrap().len(), 250);
    assert_eq!(*calls.lock().unwrap(), [0, 100, 200]);
}

// ---- budgets (largest plausible inputs) -------------------------------------------------------

/// 500 pages of 100 library songs in the live shape.
fn big_library() -> Vec<String> {
    (0..500).map(|p| lib_page_json(p * 100, 100, 50_000)).collect()
}

#[test]
fn budget_map_50k_library_songs_under_400ms() {
    let pages = big_library();
    let bytes: usize = pages.iter().map(String::len).sum();
    let started = Instant::now();
    let mut songs: Vec<Song> = Vec::with_capacity(50_000);
    for p in &pages {
        songs.extend(songs_page(p).unwrap().items);
    }
    let elapsed = started.elapsed();
    println!("mapped 50,000 songs ({:.1} MB of JSON) in {elapsed:?}", bytes as f64 / 1e6);
    assert_eq!(songs.len(), 50_000);
    assert_eq!(songs[0].library_id.as_deref(), Some("i.SyNtH00000000"));
    assert_eq!(songs[49_999].catalog_id.as_deref(), Some("1400049999"));
    assert_eq!(songs[12_345].name, "Track 012345 \"Quoted\"");
    assert!(elapsed < Duration::from_millis(400), "mapping 50k songs took {elapsed:?}");
}

#[test]
fn budget_collect_50k_library_songs_with_workers_under_400ms() {
    // The library_songs path minus the network: pages parsed on the worker threads, reassembled.
    let pages = big_library();
    let fetch = |offset: usize| -> Result<Page<Song>> { songs_page(&pages[offset / 100]) };
    let started = Instant::now();
    let mut calls = 0;
    let songs = collect_pages(&fetch, Some(100), &mut |_, _| calls += 1).unwrap();
    let elapsed = started.elapsed();
    println!("collected 50,000 songs through {MAX_WORKERS} workers in {elapsed:?}");
    assert_eq!(songs.len(), 50_000);
    assert_eq!(calls, 500);
    assert!(songs.iter().enumerate().all(|(i, s)| s.catalog_id.as_deref() == Some((1_400_000_000 + i).to_string().as_str())));
    assert!(elapsed < Duration::from_millis(400), "collecting 50k songs took {elapsed:?}");
}

#[test]
fn budget_parse_word_timed_ttml_under_50ms() {
    // Far beyond any real song: 2,000 word-timed lines of 8 words (about 1 MB of TTML).
    let mut doc = String::from(r#"<tt xmlns="http://www.w3.org/ns/ttml" itunes:timing="Word"><head><metadata/></head><body><div>"#);
    for l in 0..2_000u32 {
        let t = l * 1_000;
        doc.push_str(&format!(r#"<p begin="{}.{:03}" end="{}.{:03}" itunes:key="L{l}" ttm:agent="v1">"#, t / 1000, t % 1000, (t + 900) / 1000, (t + 900) % 1000));
        for w in 0..8u32 {
            let b = t + w * 100;
            doc.push_str(&format!(r#"<span begin="{}:{:02}.{:03}" end="{}:{:02}.{:03}">w&amp;{w}</span> "#, b / 60_000, b / 1000 % 60, b % 1000, (b + 90) / 60_000, (b + 90) / 1000 % 60, (b + 90) % 1000));
        }
        doc.push_str("</p>");
    }
    doc.push_str("</div></body></tt>");
    let started = Instant::now();
    let lines = parse_ttml(&doc);
    let elapsed = started.elapsed();
    println!("parsed {:.1} MB of TTML into {} lines in {elapsed:?}", doc.len() as f64 / 1e6, lines.len());
    assert_eq!(lines.len(), 2_000);
    assert_eq!(lines[1_999].start_ms, Some(1_999_000));
    assert_eq!(lines[7].text, "w&0 w&1 w&2 w&3 w&4 w&5 w&6 w&7");
    assert!(elapsed < Duration::from_millis(50), "TTML parse took {elapsed:?}");
}
