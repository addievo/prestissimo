//! Tests of the search module on synthetic fixtures shaped like the live answers (every name and
//! id is made up), and of its network glue on [`Client::faked`]: nothing is sent anywhere, and
//! the favourites request is built and inspected, never sent to Apple.

use super::*;
use crate::browse::{CategoryKind, Item};
use crate::requests::Method;
use std::sync::{Arc, Mutex};

/// `GET /v1/catalog/us/search?term=...&types=...&with=topResults`: every kind, with oddities (a
/// song not playable here, an album and a playlist with no id, a music video among the Top
/// Results, a curator that is a category rather than a show).
const SEARCH: &str = r#"{"results":{
  "topResults":{"data":[
    {"id":"9000000001","type":"artists","attributes":{"name":"Made Up Band"}},
    {"id":"9000000002","type":"songs","attributes":{"name":"Made Up Hit","artistName":"Made Up Band","albumName":"Made Up Album","durationInMillis":201000,"playParams":{"id":"9000000002","kind":"song"}}},
    {"id":"9000000099","type":"music-videos","attributes":{"name":"Made Up Video"}},
    {"id":"9000000003","type":"albums","attributes":{"name":"Made Up Album","artistName":"Made Up Band","trackCount":11}},
    {"id":"pl.synth0001","type":"playlists","attributes":{"name":"Made Up Essentials","curatorName":"Apple Music"}},
    {"id":"ra.synth0001","type":"stations","attributes":{"name":"Made Up Radio","playParams":{"format":"tracks"}}},
    {"id":"9000000010","type":"apple-curators","attributes":{"name":"The Made Up Show","kind":"Show","showHostName":"A. Host"}},
    {"id":"9000000004","type":"songs","attributes":{"name":"Seventh Hit","playParams":{"id":"9000000004","kind":"song"}}}
  ]},
  "songs":{"href":"/v1/catalog/us/search?offset=25","next":"/v1/catalog/us/search?offset=25","data":[
    {"id":"9000000002","type":"songs","attributes":{"name":"Made Up Hit","artistName":"Made Up Band","albumName":"Made Up Album","durationInMillis":201000,"playParams":{"id":"9000000002","kind":"song"}}},
    {"id":"9000000005","type":"songs","attributes":{"name":"Elsewhere Only","artistName":"Made Up Band","durationInMillis":1000}}
  ]},
  "albums":{"data":[
    {"id":"9000000003","type":"albums","attributes":{"name":"Made Up Album","artistName":"Made Up Band","releaseDate":"2001-02-03","trackCount":11}},
    {"type":"albums","attributes":{"name":"No Id"}}
  ]},
  "artists":{"data":[{"id":"9000000001","type":"artists","attributes":{"name":"Made Up Band","artwork":{"url":"https://example.invalid/{w}x{h}.jpg"}}}]},
  "playlists":{"data":[
    {"id":"pl.synth0001","type":"playlists","attributes":{"name":"Made Up Essentials","curatorName":"Apple Music"}},
    {"type":"playlists","attributes":{"name":"No Id Either"}}
  ]},
  "stations":{"data":[
    {"id":"ra.synth0001","type":"stations","attributes":{"name":"Made Up Radio","playParams":{"format":"tracks"}}},
    {"id":"ra.synth0002","type":"stations","attributes":{"name":"Made Up One","isLive":true,"playParams":{"format":"stream"}}}
  ]},
  "apple-curators":{"data":[
    {"id":"9000000010","type":"apple-curators","attributes":{"name":"The Made Up Show","kind":"Show","showHostName":"A. Host"}},
    {"id":"9000000011","type":"apple-curators","attributes":{"name":"Made Up Category","kind":"Genre"}}
  ]}
},"meta":{"results":{"order":["topResults","songs","albums","artists","playlists","stations","apple-curators"]}}}"#;

/// `GET /v1/recommendations/us?name=search-landing&platform=web`: a titled group with an
/// editorial item to a multi-room, then categories (curators), a show, a link to the charts, a
/// repeat and links nothing opens.
const LANDING: &str = r#"{"data":[
  {"id":"15-synth1","type":"personal-recommendation","attributes":{"kind":"music-recommendations","title":{"stringForDisplay":"Browse Categories"}},
   "relationships":{"contents":{"data":[
     {"id":"8000000001","type":"editorial-items","attributes":{"editorialNotes":{"name":"Made Up Season"},"link":{"url":"https://music.apple.com/us/multi-room/8000000101"}}}
   ]}}},
  {"id":"15-synth2","type":"personal-recommendation","attributes":{"kind":"music-recommendations"},
   "relationships":{"contents":{"data":[
     {"id":"8000000002","type":"apple-curators","attributes":{"name":"Made Up Pop","kind":"Genre","artwork":{"url":"https://example.invalid/pop.jpg"}}},
     {"id":"8000000003","type":"editorial-items","attributes":{"editorialNotes":{"name":"Charts"},"link":{"url":"https://itunes.apple.com/WebObjects/MZStore.woa/wa/viewTop?genreId=34"}}},
     {"id":"8000000004","type":"apple-curators","attributes":{"name":"Made Up Radio Show","kind":"Show"}},
     {"id":"8000000005","type":"editorial-items","attributes":{"editorialNotes":{"name":"Made Up Room"},"link":{"url":"https://music.apple.com/us/room/8000000105"}}},
     {"id":"8000000006","type":"editorial-items","attributes":{"editorialNotes":{"name":"Rock Charts"},"link":{"url":"https://itunes.apple.com/WebObjects/MZStore.woa/wa/viewTop?genreId=21&popId=1"}}},
     {"id":"8000000002","type":"apple-curators","attributes":{"name":"Made Up Pop","kind":"Genre"}},
     {"id":"8000000007","type":"editorial-items","attributes":{"editorialNotes":{"name":"A Video"},"link":{"url":"https://music.apple.com/us/music-video/x/8000000107"}}},
     {"id":"8000000008","type":"activities","attributes":{"name":"Made Up Activity"}},
     {"id":"8000000009","type":"editorial-items","attributes":{"editorialNotes":{"name":"Made Up Curator"},"link":{"url":"https://music.apple.com/us/curator/made-up-curator/8000000109"}}}
   ]}}}
]}"#;

/// `GET /v1/catalog/us/genres`: the root genre, then two genres.
const GENRES_BODY: &str = r#"{"data":[
  {"id":"34","type":"genres","attributes":{"name":"Music","url":"https://music.apple.com/us/genre/34"}},
  {"id":"20","type":"genres","attributes":{"name":"Alternative","parentId":"34","parentName":"Music"}},
  {"id":"14","type":"genres","attributes":{"name":"Pop","parentId":"34","parentName":"Music"}}
]}"#;

/// `GET /v1/catalog/us/charts?genre=14&types=songs,albums,playlists`.
const GENRE_CHARTS: &str = r#"{"results":{
  "songs":[{"chart":"most-played","name":"Top Songs","data":[{"id":"9100000001","type":"songs","attributes":{"name":"Chart Song","playParams":{"id":"9100000001","kind":"song"}}}]}],
  "albums":[{"chart":"most-played","name":"Top Albums","data":[{"id":"9100000002","type":"albums","attributes":{"name":"Chart Album"}}]}]
},"meta":{"results":{"order":["most-played:songs","most-played:albums"]}}}"#;

/// `GET /v1/editorial/us/groupings?platform=web&genre=14`: a grouping with a tab of two shelves.
const GENRE_ROOM: &str = r#"{"data":[{"id":"7000000001","type":"groupings","attributes":{"name":"Made Up Pop Room"},
  "relationships":{"tabs":{"data":[{"id":"default","type":"editorial-elements","relationships":{"children":{"data":[
    {"id":"7000000011","type":"editorial-elements","attributes":{"name":"Featured This Week"},
     "relationships":{"contents":{"data":[{"id":"pl.synth0011","type":"playlists","attributes":{"name":"Room Playlist"}}]}}},
    {"id":"7000000012","type":"editorial-elements","attributes":{"name":"New Releases"},
     "relationships":{"contents":{"data":[{"id":"9100000012","type":"albums","attributes":{"name":"Room Album"}}]}}}
  ]}}}]}}}]}"#;

/// `GET /v1/editorial/us/multirooms/8000000101?platform=web`: titled children, one blank.
const MULTIROOM: &str = r#"{"data":[{"id":"8000000101","type":"multirooms","relationships":{"children":{"data":[
  {"id":"7000000021","type":"editorial-elements","attributes":{"name":" "}},
  {"id":"7000000022","type":"editorial-elements","attributes":{"name":"Party"},
   "relationships":{"contents":{"data":[{"id":"pl.synth0022","type":"playlists","attributes":{"name":"Party Playlist"}}]}}}
]}}}]}"#;

/// `GET /v1/editorial/us/rooms/8000000105?platform=web`: one shelf.
const ROOM: &str = r#"{"data":[{"id":"8000000105","type":"rooms","attributes":{"title":"Made Up Room"},
  "relationships":{"contents":{"data":[{"id":"pl.synth0105","type":"playlists","attributes":{"name":"Room Pick"}}]}}}]}"#;

/// `GET /v1/catalog/us/apple-curators/8000000002`: a category curator and its grouping.
const CURATOR: &str = r#"{"data":[{"id":"8000000002","type":"apple-curators","attributes":{"name":"Made Up Pop","kind":"Genre"},
  "relationships":{"grouping":{"data":[{"id":"7000000002","type":"groupings","href":"/v1/editorial/us/groupings/7000000002"}]},
  "playlists":{"data":[{"id":"pl.synth0031","type":"playlists"}]}}}]}"#;

/// `GET /v1/me/recommendations?name=listen-now&platform=web&timezone=...`: Top Picks first.
const LISTEN_NOW: &str = r#"{"data":[
  {"id":"rec-1","type":"personal-recommendation","attributes":{"kind":"music-recommendations","display":{"kind":"MusicNotesHeroShelf"},"title":{"stringForDisplay":"Top Picks for You"}},
   "relationships":{"contents":{"data":[
     {"id":"pl.pm-synth1","type":"playlists","attributes":{"name":"Made Up Mix"}},
     {"id":"9200000001","type":"albums","attributes":{"name":"Picked Album"}},
     {"id":"ra.synth0201","type":"stations","attributes":{"name":"Picked Station","playParams":{"format":"tracks"}}}
   ]}}},
  {"id":"rec-2","type":"personal-recommendation","attributes":{"kind":"recently-played","display":{"kind":"MusicCoverShelf"},"title":{"stringForDisplay":"Recently Played"}},
   "relationships":{"contents":{"data":[{"id":"9200000002","type":"albums","attributes":{"name":"Played Album"}}]}}}
]}"#;

fn tag(item: &Item) -> String {
    match item {
        Item::Song(s) => format!("song:{}", s.catalog_id.as_deref().unwrap_or("-")),
        Item::Album(a) => format!("album:{}", a.catalog_id.as_deref().unwrap_or("-")),
        Item::Playlist(p) => format!("playlist:{}", p.catalog_id.as_deref().unwrap_or("-")),
        Item::Artist(a) => format!("artist:{}", a.catalog_id.as_deref().unwrap_or("-")),
        Item::Station(s) => format!("station:{}", s.id),
        Item::Category(c) => format!("category:{}", c.id),
        Item::Show(s) => format!("show:{}", s.id),
    }
}

fn tags(items: &[Item]) -> Vec<String> {
    items.iter().map(tag).collect()
}

#[test]
fn one_answer_carries_every_kind_and_the_top_results() {
    let a = search_answer(SEARCH).unwrap();
    assert_eq!(
        tags(&a.top),
        ["artist:9000000001", "song:9000000002", "album:9000000003", "playlist:pl.synth0001", "station:ra.synth0001", "show:9000000010"],
        "every kind but the video, at most {TOP_RESULTS}"
    );
    let ids: Vec<Option<&str>> = a.songs.iter().map(|s| s.catalog_id.as_deref()).collect();
    assert_eq!(ids, [Some("9000000002"), None], "a song not playable here has no catalogue id");
    assert_eq!((a.songs[0].name.as_str(), a.songs[0].artist.as_str(), a.songs[0].duration_ms), ("Made Up Hit", "Made Up Band", 201_000));
    assert_eq!(a.albums.len(), 1, "an album with no id is left out");
    assert_eq!((a.albums[0].name.as_str(), a.albums[0].year, a.albums[0].track_count), ("Made Up Album", Some(2001), Some(11)));
    assert_eq!(a.artists.len(), 1);
    assert_eq!(a.artists[0].artwork.as_deref(), Some("https://example.invalid/{w}x{h}.jpg"));
    assert_eq!(a.playlists.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Made Up Essentials"]);
    assert_eq!(a.playlists[0].curator.as_deref(), Some("Apple Music"));
    assert_eq!(a.stations.iter().map(|s| (s.id.as_str(), s.live)).collect::<Vec<_>>(), [("ra.synth0001", false), ("ra.synth0002", true)]);
    assert_eq!(a.shows.len(), 1, "a curator that is a category is not a show");
    assert_eq!((a.shows[0].name.as_str(), a.shows[0].subtitle.as_str(), a.shows[0].episode), ("The Made Up Show", "A. Host", false));
    assert!(!a.is_empty());
}

#[test]
fn odd_search_answers_are_empty_or_an_error_never_a_panic() {
    for body in [r#"{}"#, r#"{"results":{}}"#, r#"{"results":null}"#, r#"{"results":{"songs":{"data":null},"topResults":{"data":[1,"x",null]}}}"#, "[]"] {
        let a = search_answer(body).unwrap();
        assert!(a.is_empty(), "{body}");
    }
    assert!(search_answer("<html>").is_err());
}

#[test]
fn the_search_is_one_request_for_every_kind() {
    let r = search_request("us", "  made up band ", 30).unwrap();
    assert_eq!(r.method, Method::Get);
    assert_eq!(r.path, "/v1/catalog/us/search");
    let q: Vec<(&str, &str)> = r.query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(q, [("term", "made up band"), ("types", SEARCH_TYPES), ("with", "topResults"), ("limit", "25")]);
    assert!(search_request("", "x", 5).is_err(), "no storefront, no request");
    assert!(search_request("u/s", "x", 5).is_err());
}

#[test]
fn favouriting_an_artist_is_a_post_to_the_favourites_and_removing_it_a_delete() {
    let on = favourite_artist_request("9000000001", true).unwrap();
    assert_eq!((on.method, on.path.as_str()), (Method::Post, "/v1/me/favorites"));
    assert_eq!(on.query, [("ids[artists]".to_string(), "9000000001".to_string())]);
    assert_eq!(on.body, None);
    let off = favourite_artist_request("9000000001", false).unwrap();
    assert_eq!((off.method, off.path.as_str()), (Method::Delete, "/v1/me/favorites"));
    assert_eq!(off.query, on.query);
    for bad in ["", "..", "a/b", "1?x=2", "r.LibraryArtist", "i.LibrarySong"] {
        assert!(favourite_artist_request(bad, true).is_err(), "{bad:?}");
    }
}

#[test]
fn browse_categories_come_in_apples_order_with_the_charts_and_without_repeats() {
    let (title, cats) = landing_categories(LANDING).unwrap();
    assert_eq!(title, "Browse Categories");
    let got: Vec<(String, CategoryKind, &str)> = cats.iter().map(|c| (c.id.clone(), c.kind, c.name.as_str())).collect();
    assert_eq!(
        got,
        [
            ("multiroom.8000000101".to_string(), CategoryKind::Room, "Made Up Season"),
            ("curator.8000000002".to_string(), CategoryKind::Room, "Made Up Pop"),
            (CHARTS_KEY.to_string(), CategoryKind::Room, "Charts"),
            ("room.8000000105".to_string(), CategoryKind::Room, "Made Up Room"),
            ("21".to_string(), CategoryKind::Genre, "Rock Charts"),
            ("curator.8000000109".to_string(), CategoryKind::Room, "Made Up Curator"),
        ],
        "shows, videos, activities and repeats are left out"
    );
    assert_eq!(cats[1].artwork.as_deref(), Some("https://example.invalid/pop.jpg"));
    let keys: Vec<String> = cats.iter().map(category_key).collect();
    assert_eq!(keys, ["room:multiroom.8000000101", "room:curator.8000000002", "charts", "room:room.8000000105", "genre:21", "room:curator.8000000109"]);

    // No link to the charts: they come first anyway; nothing at all: the charts alone.
    let (title, cats) = landing_categories(r#"{"data":[{"relationships":{"contents":{"data":[{"id":"1","type":"apple-curators","attributes":{"name":"X","kind":"Genre"}}]}}}]}"#).unwrap();
    assert_eq!(title, CATEGORIES);
    assert_eq!(cats.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), [CHARTS_KEY, "curator.1"]);
    assert_eq!(landing_categories(r#"{}"#).unwrap().1, [charts_category()]);
    assert!(landing_categories("nope").is_err());
}

#[test]
fn genres_leave_out_the_whole_store_and_open_their_own_pages() {
    let g = genre_categories(GENRES_BODY).unwrap();
    assert_eq!(g.iter().map(|c| (c.id.as_str(), c.name.as_str())).collect::<Vec<_>>(), [("20", "Alternative"), ("14", "Pop")]);
    assert!(g.iter().all(|c| c.kind == CategoryKind::Genre));
    assert_eq!(category_key(&g[1]), "genre:14");
    // A list with no parents at all keeps every genre; odd items are skipped.
    let flat = genre_categories(r#"{"data":[{"id":"5","type":"genres","attributes":{"name":"Classical"}},{"id":"../x","attributes":{"name":"Bad"}},{"id":"6"}]}"#).unwrap();
    assert_eq!(flat.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["5"]);
    let page = browse_page(landing_categories(LANDING).unwrap(), g);
    assert_eq!(page.shelves.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["Browse Categories", GENRES]);
    assert_eq!(page.shelves[1].items.len(), 2);
    assert!(browse_page((CATEGORIES.into(), Vec::new()), Vec::new()).shelves.is_empty());
}

#[test]
fn rooms_and_genre_pages_read_as_shelves_under_their_titles() {
    let room = editorial_page(ROOM).unwrap();
    assert_eq!(room.title, "Made Up Room");
    assert_eq!(room.shelves.iter().map(|s| (s.title.as_str(), tags(&s.items))).collect::<Vec<_>>(), [("Made Up Room", vec!["playlist:pl.synth0105".to_string()])]);
    let multi = editorial_page(MULTIROOM).unwrap();
    assert_eq!(multi.shelves.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["Party"]);
    let grouping = editorial_page(GENRE_ROOM).unwrap();
    assert_eq!(grouping.title, "Made Up Pop Room");
    assert_eq!(grouping.shelves.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["Featured This Week", "New Releases"]);
    let charts = shelves::charts(GENRE_CHARTS).unwrap();
    let page = genre_page(Some(charts.clone()), Some(grouping));
    assert_eq!(page.title, "Made Up Pop Room");
    assert_eq!(page.shelves.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["Top Songs", "Top Albums", "Featured This Week", "New Releases"]);
    let alone = genre_page(Some(charts), None);
    assert_eq!(alone.title, "", "named after the category it was opened from");
    assert_eq!(alone.shelves.len(), 2);
    assert_eq!(curator_grouping(CURATOR).unwrap(), (Some("7000000002".to_string()), "Made Up Pop".to_string()));
    assert_eq!(curator_grouping(r#"{"data":[{"id":"1","attributes":{"name":"Lonely"}}]}"#).unwrap(), (None, "Lonely".to_string()));
    assert!(curator_grouping(r#"{"data":[]}"#).is_err());
}

#[test]
fn top_picks_are_the_hero_shelf_that_starts_listen_now_and_lead_home() {
    let picks = top_picks(LISTEN_NOW).unwrap().expect("top picks");
    assert_eq!(picks.title, "Top Picks for You");
    assert_eq!(tags(&picks.items), ["playlist:pl.pm-synth1", "album:9200000001", "station:ra.synth0201"]);
    // No hero shelf first: no Top Picks (Recently Played is never taken for them).
    let no_hero = LISTEN_NOW.replacen("MusicNotesHeroShelf", "MusicCoverShelf", 1);
    assert_eq!(top_picks(&no_hero).unwrap(), None);
    assert_eq!(top_picks(r#"{"data":[]}"#).unwrap(), None);
    assert!(top_picks("nope").is_err());

    let shelf = |t: &str| Shelf { title: t.into(), items: vec![Item::Station(Station { id: "ra.x".into(), ..Station::default() })] };
    let home = Page { title: "Home".into(), shelves: vec![shelf("Recently Played"), shelf("Made for You")], ..Page::default() };
    let titles = |p: &Page| p.shelves.iter().map(|s| s.title.clone()).collect::<Vec<_>>();
    let page = with_top_picks(Ok(home.clone()), Ok(Some(picks.clone()))).unwrap();
    assert_eq!(titles(&page), ["Top Picks for You", "Recently Played", "Made for You"]);
    // Home has them already, or there are none, or they failed: Home as it is.
    let has = Page { shelves: vec![shelf("TOP PICKS FOR YOU")], ..Page::default() };
    assert_eq!(titles(&with_top_picks(Ok(has), Ok(Some(picks.clone()))).unwrap()), ["TOP PICKS FOR YOU"]);
    assert_eq!(with_top_picks(Ok(home.clone()), Ok(None)).unwrap(), home);
    assert_eq!(with_top_picks(Ok(home.clone()), Err(anyhow!("offline"))).unwrap(), home);
    // Home failed: the picks alone; both failed: Home's failure.
    assert_eq!(titles(&with_top_picks(Err(anyhow!("offline")), Ok(Some(picks))).unwrap()), ["Top Picks for You"]);
    assert!(format!("{:#}", with_top_picks(Err(anyhow!("home broke")), Ok(None)).unwrap_err()).contains("home broke"));
}

#[test]
fn the_utc_offset_reads_as_apple_wants_it() {
    assert_eq!(format_offset(0), "+00:00");
    assert_eq!(format_offset(660), "+11:00");
    assert_eq!(format_offset(-300), "-05:00");
    assert_eq!(format_offset(345), "+05:45");
    assert_eq!(format_offset(-570), "-09:30");
    assert_eq!(format_offset(10_000), "+14:00", "clamped to the widest real offset");
    let here = utc_offset();
    let b = here.as_bytes();
    assert!(b.len() == 6 && (b[0] == b'+' || b[0] == b'-') && b[3] == b':', "{here}");
    let q = listen_now_request("+11:00");
    assert_eq!(q.path, "/v1/me/recommendations");
    assert!(q.query.contains(&("timezone".into(), "+11:00".into())) && q.query.contains(&("name".into(), "listen-now".into())));
}

// ---- the network glue, on a made-up Apple Music ------------------------------------------------

type Log = Arc<Mutex<Vec<String>>>;

fn client(route: impl Fn(&str, &str, &[(&str, &str)]) -> (u16, String) + Send + Sync + 'static) -> (Client, Log) {
    let log: Log = Arc::default();
    let l = log.clone();
    let c = Client::faked("us", move |method, path, query, _body| {
        let q: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
        l.lock().unwrap().push(format!("{method} {path}?{}", q.join("&")));
        Ok(route(method, path, query))
    });
    (c, log)
}

fn logged(log: &Log) -> Vec<String> {
    let mut v = log.lock().unwrap().clone();
    v.sort();
    v
}

fn ok(body: &str) -> (u16, String) {
    (200, body.to_string())
}

fn refused() -> (u16, String) {
    (400, r#"{"errors":[{"status":"400"}]}"#.to_string())
}

#[test]
fn a_search_is_one_get_and_an_empty_term_is_none() {
    let (c, log) = client(|_: &str, _: &str, _: &[(&str, &str)]| ok(SEARCH));
    let a = c.search_all("made up", 25).unwrap();
    assert_eq!(a.top.len(), TOP_RESULTS);
    assert_eq!(logged(&log), [format!("GET /v1/catalog/us/search?term=made up&types={SEARCH_TYPES}&with=topResults&limit=25")]);
    assert!(c.search_all("   ", 25).unwrap().is_empty());
    assert_eq!(logged(&log).len(), 1, "nothing asked for a blank term");
    let (c, _) = client(|_: &str, _: &str, _: &[(&str, &str)]| (404, String::new()));
    assert!(c.search_all("x y", 5).unwrap().is_empty());
    let (c, _) = client(|_: &str, _: &str, _: &[(&str, &str)]| refused());
    assert!(format!("{:#}", c.search_all("x y", 5).unwrap_err()).contains("HTTP 400"));
}

#[test]
fn browse_categories_ask_for_the_landing_and_the_genres_together() {
    let route = |landing: (u16, String), genres: (u16, String)| {
        move |_: &str, path: &str, _: &[(&str, &str)]| match path {
            "/v1/recommendations/us" => landing.clone(),
            "/v1/catalog/us/genres" => genres.clone(),
            _ => (418, String::new()),
        }
    };
    let (c, log) = client(route(ok(LANDING), ok(GENRES_BODY)));
    let page = c.browse_categories().unwrap();
    assert_eq!(page.shelves.iter().map(|s| (s.title.as_str(), s.items.len())).collect::<Vec<_>>(), [("Browse Categories", 6), (GENRES, 2)]);
    assert_eq!(
        logged(&log),
        [
            "GET /v1/catalog/us/genres?limit=100",
            "GET /v1/recommendations/us?name=search-landing&platform=web&omit[resource]=autos&types=activities,apple-curators,editorial-items",
        ]
    );
    // The landing failed: the charts and the genres still show; both failed: the landing's error.
    let (c, _) = client(route(refused(), ok(GENRES_BODY)));
    let page = c.browse_categories().unwrap();
    assert_eq!(tags(&page.shelves[0].items), ["category:charts"]);
    assert_eq!(page.shelves[1].items.len(), 2);
    let (c, _) = client(route(refused(), refused()));
    assert!(format!("{:#}", c.browse_categories().unwrap_err()).contains("/v1/recommendations/us"));
}

#[test]
fn a_genre_page_is_its_charts_and_its_room_and_shows_whatever_loaded() {
    let route = |charts: (u16, String), room: (u16, String)| {
        move |_: &str, path: &str, _: &[(&str, &str)]| match path {
            "/v1/catalog/us/charts" => charts.clone(),
            "/v1/editorial/us/groupings" => room.clone(),
            _ => (418, String::new()),
        }
    };
    let (c, log) = client(route(ok(GENRE_CHARTS), ok(GENRE_ROOM)));
    let page = c.genre_page("14").unwrap();
    assert_eq!(page.title, "Made Up Pop Room");
    assert_eq!(page.shelves.len(), 4);
    assert_eq!(
        logged(&log),
        ["GET /v1/catalog/us/charts?genre=14&types=songs,albums,playlists&limit=50", "GET /v1/editorial/us/groupings?platform=web&genre=14"]
    );
    let (c, _) = client(route(ok(GENRE_CHARTS), (404, String::new())));
    assert_eq!(c.genre_page("14").unwrap().shelves.len(), 2, "no room: the charts");
    let (c, _) = client(route(refused(), ok(GENRE_ROOM)));
    assert_eq!(c.genre_page("14").unwrap().shelves.len(), 2, "no charts: the room");
    let (c, _) = client(route(refused(), refused()));
    assert!(c.genre_page("14").is_err());
    let (c, _) = client(route((404, String::new()), (404, String::new())));
    assert!(c.genre_page("14").is_err(), "nothing at all is said, not shown as an empty page");
    let (c, log) = client(route(ok(GENRE_CHARTS), ok(GENRE_ROOM)));
    assert!(c.genre_page("../me").is_err());
    assert!(logged(&log).is_empty(), "a bad id is never sent");
}

#[test]
fn a_room_page_follows_its_kind_and_a_category_curator_leads_to_its_grouping() {
    let (c, log) = client(|_: &str, path: &str, _: &[(&str, &str)]| match path {
        "/v1/catalog/us/apple-curators/8000000002" => ok(CURATOR),
        "/v1/editorial/us/groupings/7000000002" => ok(GENRE_ROOM),
        "/v1/editorial/us/multirooms/8000000101" => ok(MULTIROOM),
        "/v1/editorial/us/rooms/8000000105" => ok(ROOM),
        "/v1/editorial/us/groupings/7000000003" => ok(GENRE_ROOM),
        "/v1/catalog/us/apple-curators/8000000099" => ok(r#"{"data":[{"id":"8000000099","attributes":{"name":"Roomless"}}]}"#),
        "/v1/catalog/us/apple-curators/8000000099/playlists" => {
            ok(r#"{"data":[{"id":"pl.synth0099","type":"playlists","attributes":{"name":"Curated"}}]}"#)
        }
        _ => (404, String::new()),
    });
    let page = c.room_page("curator.8000000002").unwrap();
    assert_eq!(page.title, "Made Up Pop Room");
    assert_eq!(page.shelves.len(), 2);
    assert_eq!(logged(&log), ["GET /v1/catalog/us/apple-curators/8000000002?", "GET /v1/editorial/us/groupings/7000000002?platform=web"]);
    assert_eq!(c.room_page("multiroom.8000000101").unwrap().shelves.len(), 1);
    assert_eq!(c.room_page("room.8000000105").unwrap().title, "Made Up Room");
    assert_eq!(c.room_page("grouping.7000000003").unwrap().shelves.len(), 2);
    let roomless = c.room_page("curator.8000000099").unwrap();
    assert_eq!((roomless.title.as_str(), tags(&roomless.shelves[0].items)), ("Roomless", vec!["playlist:pl.synth0099".to_string()]));
    for bad in ["curator.", "nothing", "attic.1", "room.../me", "room.1/2"] {
        assert!(c.room_page(bad).is_err(), "{bad}");
    }
    assert!(c.room_page("room.404404").is_err(), "a room that is not there says so");
}

#[test]
fn top_picks_ask_listen_now_with_the_platform_and_offset() {
    let (c, log) = client(|_: &str, path: &str, _: &[(&str, &str)]| match path {
        "/v1/me/recommendations" => ok(LISTEN_NOW),
        _ => (418, String::new()),
    });
    assert_eq!(c.top_picks().unwrap().map(|s| s.items.len()), Some(3));
    let asked = logged(&log);
    assert_eq!(asked.len(), 1);
    assert!(asked[0].starts_with("GET /v1/me/recommendations?name=listen-now&platform=web&timezone="), "{}", asked[0]);
    let (c, _) = client(|_: &str, _: &str, _: &[(&str, &str)]| (404, String::new()));
    assert_eq!(c.top_picks().unwrap(), None);
}

#[test]
fn favouriting_an_artist_on_a_made_up_apple_music_posts_once_and_removing_a_missing_one_is_done() {
    // Answered by the fake: nothing leaves this process.
    let (c, log) = client(|method: &str, _: &str, _: &[(&str, &str)]| match method {
        "POST" => (204, String::new()),
        "DELETE" => (404, String::new()),
        _ => (418, String::new()),
    });
    c.favourite_artist("9000000001", true).unwrap();
    c.favourite_artist("9000000001", false).unwrap();
    assert_eq!(logged(&log), ["DELETE /v1/me/favorites?ids[artists]=9000000001", "POST /v1/me/favorites?ids[artists]=9000000001"]);
    let (c, log) = client(|_: &str, _: &str, _: &[(&str, &str)]| (401, String::new()));
    assert!(format!("{:#}", c.favourite_artist("9000000001", true).unwrap_err()).contains("refused"));
    assert_eq!(logged(&log).len(), 1, "a refused POST is never sent again");
    assert!(c.favourite_artist("r.Library", true).is_err());
    assert_eq!(logged(&log).len(), 1);
}
