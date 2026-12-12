//! Tests of the browsing side (Home, New, Radio, Charts, artist and album pages, library lists,
//! stations, ratings, credits, links, share links) and of the write requests, on synthetic
//! fixtures shaped like the live answers. Every name and id here is made up. Nothing is sent:
//! the write requests are built and inspected, never executed.

use crate::browse::{share_url, Credit, Item, Rating, Shelf, Station};
use crate::client::url_safe;
use crate::models::{Album, Artist, Playlist, Song};
use crate::requests::{
    add_to_library_request, add_to_playlist_request, check_write, create_playlist_request, delete_from_library_request,
    next_tracks_request, rate_request, Method, Request,
};
use crate::shelves::{self, plain_text};
use crate::wire::artists_page;
use serde_json::json;
use std::time::{Duration, Instant};

// ---- helpers -----------------------------------------------------------------------------------

fn titles(shelves: &[Shelf]) -> Vec<&str> {
    shelves.iter().map(|s| s.title.as_str()).collect()
}

fn counts(shelves: &[Shelf]) -> Vec<usize> {
    shelves.iter().map(|s| s.items.len()).collect()
}

/// A short label for an item: its kind and its first id.
fn tag(item: &Item) -> String {
    match item {
        Item::Song(s) => format!("song:{}", s.catalog_id.as_deref().or(s.library_id.as_deref()).unwrap_or("-")),
        Item::Album(a) => format!("album:{}", a.catalog_id.as_deref().or(a.library_id.as_deref()).unwrap_or("-")),
        Item::Playlist(p) => format!("playlist:{}", p.catalog_id.as_deref().or(p.library_id.as_deref()).unwrap_or("-")),
        Item::Artist(a) => format!("artist:{}", a.catalog_id.as_deref().or(a.library_id.as_deref()).unwrap_or("-")),
        Item::Station(s) => format!("station:{}", s.id),
        Item::Category(c) => format!("category:{}", c.id),
        Item::Show(s) => format!("show:{}", s.id),
    }
}

fn tags(shelf: &Shelf) -> Vec<String> {
    shelf.items.iter().map(tag).collect()
}

fn song(catalog: Option<&str>, library: Option<&str>) -> Song {
    Song { catalog_id: catalog.map(Into::into), library_id: library.map(Into::into), name: "Test Song".into(), ..Song::default() }
}

fn station(id: &str, live: bool) -> Station {
    Station { id: id.into(), name: format!("Station {id}"), live, ..Station::default() }
}

// ---- fixtures ----------------------------------------------------------------------------------

/// `GET /v1/me/recommendations`: a hero shelf of mixes, Recently Played (with a library album),
/// Stations for You, a More Like shelf with a video and an id-less album, a group of nested
/// groups (one untitled), an empty group, contents that are not a list, odd items.
const HOME: &str = r#"{"data":[
 {"id":"6-t1","type":"personal-recommendation","attributes":{"display":{"kind":"MusicNotesHeroShelf"},"kind":"music-recommendations",
   "resourceTypes":["playlists"],"title":{"stringForDisplay":"Playlists Made for You"}},
  "relationships":{"contents":{"data":[
    {"id":"pl.pm-synth0001","type":"playlists","attributes":{"name":"Synthetic Mix","curatorName":"Test Curator",
      "artwork":{"url":"https://example.invalid/mix/{w}x{h}bb.jpg"},"description":{"standard":"Made for a test."},
      "playParams":{"id":"pl.pm-synth0001","kind":"playlist"}}},
    {"id":"pl.pm-synth0002","type":"playlists","attributes":{"name":"Second Mix"}}]}}},
 {"id":"6-t2","type":"personal-recommendation","attributes":{"kind":"recently-played","title":{"stringForDisplay":"Recently Played"}},
  "relationships":{"contents":{"data":[
    {"id":"1000000001","type":"albums","attributes":{"name":"Made Up Album","artistName":"Test Artist One","releaseDate":"2019-05-17",
      "trackCount":11,"playParams":{"id":"1000000001","kind":"album"}}},
    {"id":"ra.u-synthpersonal","type":"stations","attributes":{"name":"Test Station","isLive":false,"kind":"user",
      "playParams":{"format":"tracks","id":"ra.u-synthpersonal","kind":"radioStation"}}},
    {"id":"l.SynthLib","type":"library-albums","attributes":{"name":"Library Album","artistName":"Test Artist Two"},
      "relationships":{"catalog":{"data":[{"id":"1000000002","type":"albums"}]}}}]}}},
 {"id":"6-t3","type":"personal-recommendation","attributes":{"kind":"music-recommendations","title":{"stringForDisplay":"Stations for You"}},
  "relationships":{"contents":{"data":[
    {"id":"ra.1000000010","type":"stations","attributes":{"name":"Test Artist One Station","playParams":{"format":"tracks"}}},
    {"id":"ra.u-synthpersonal","type":"stations","attributes":{"name":"Test Station","playParams":{"format":"tracks"}}}]}}},
 {"id":"6-t4","type":"personal-recommendation","attributes":{"title":{"stringForDisplay":"More Like Made Up Album"}},
  "relationships":{"contents":{"data":[
    {"id":"2000000001","type":"music-videos","attributes":{"name":"A Video"}},
    {"id":"1000000003","type":"albums","attributes":{"name":"Similar Album","artistName":"Test Artist Three"}},
    {"type":"albums","attributes":{"name":"No Id Album"}},
    {"id":"1000000004","type":"songs","attributes":{"name":"A Song","artistName":"Test Artist Three","durationInMillis":180000,
      "playParams":{"id":"1000000004","kind":"song"}}}]}}},
 {"id":"6-t5","type":"personal-recommendation","attributes":{"isGroupRecommendation":true,"title":{"stringForDisplay":"Moods"}},
  "relationships":{"recommendations":{"data":[
    {"id":"6-n1","type":"personal-recommendation","attributes":{"title":{"stringForDisplay":"Chill"}},
     "relationships":{"contents":{"data":[{"id":"pl.synth0003","type":"playlists","attributes":{"name":"Chill Test"}}]}}},
    {"id":"6-n2","type":"personal-recommendation","attributes":{},
     "relationships":{"contents":{"data":[{"id":"pl.synth0004","type":"playlists","attributes":{"name":"Untitled Group List"}}]}}}]}}},
 {"id":"6-t6","type":"personal-recommendation","attributes":{"title":{"stringForDisplay":"Empty"}},"relationships":{"contents":{"data":[]}}},
 {"id":"6-t7","type":"personal-recommendation","attributes":{"title":"Plain Title"},"relationships":{"contents":{"data":{"not":"a list"}}}},
 {"id":"6-t8","type":"personal-recommendation","attributes":{"title":{"stringForDisplay":"Odd Items"}},
  "relationships":{"contents":{"data":[1,"x",null,{"type":"albums","id":"1000000005","attributes":"not an object"},
    {"id":"1000000006","type":"albums","attributes":{"name":"Fine Album"}}]}}},
 "not a group",
 null
]}"#;

/// `GET /v1/editorial/us/groupings?platform=web&name=music`: one tab; a carousel of cards (one
/// a video), titled shelves, a video-only shelf, an empty shelf, a links element and a section
/// with titled children.
const NEW: &str = r#"{"data":[{"id":"900001","type":"groupings","attributes":{"name":"Music"},
 "relationships":{"curator":{"data":[]},"tabs":{"data":[{"id":"tab1","type":"editorial-elements","attributes":{"editorialElementKind":"382"},
  "relationships":{"children":{"data":[
   {"id":"e1","type":"editorial-elements","attributes":{"editorialElementKind":"316","displayStyle":"x"},"relationships":{"children":{"data":[
     {"id":"e1a","type":"editorial-elements","attributes":{"designBadge":"NEW ALBUM","editorialElementKind":"317"},
      "relationships":{"contents":{"data":[{"id":"1000000101","type":"albums","attributes":{"name":"Featured Album","artistName":"Test Artist Four"}}]}}},
     {"id":"e1b","type":"editorial-elements","attributes":{"designBadge":"INTERVIEW"},
      "relationships":{"contents":{"data":[{"id":"2000000101","type":"music-videos","attributes":{"name":"Interview"}}]}}},
     {"id":"e1c","type":"editorial-elements","attributes":{"designBadge":"UPDATED PLAYLIST"},
      "relationships":{"contents":{"data":[{"id":"pl.synth0101","type":"playlists","attributes":{"name":"Featured List","curatorName":"Test Curator"}}]}}}]}}},
   {"id":"e2","type":"editorial-elements","attributes":{"editorialElementKind":"327","name":"Best New Songs"},
    "relationships":{"contents":{"data":[
      {"id":"1000000102","type":"songs","attributes":{"name":"New Song One","artistName":"Test Artist Four","playParams":{"id":"1000000102","kind":"song"}}},
      {"id":"1000000103","type":"songs","attributes":{"name":"New Song Two","artistName":"Test Artist Five","playParams":{"id":"1000000103","kind":"song"}}}]},
     "room":{"data":[]}}},
   {"id":"e3","type":"editorial-elements","attributes":{"name":"New Music Videos"},"relationships":{"contents":{"data":[{"id":"2000000102","type":"music-videos"}]}}},
   {"id":"e4","type":"editorial-elements","attributes":{"name":"Local Broadcasters"},"relationships":{"contents":{"data":[]}}},
   {"id":"e5","type":"editorial-elements","attributes":{"editorialElementKind":"391","name":"More to Explore","links":[{"label":"x"}]}},
   {"id":"e6","type":"editorial-elements","attributes":{"name":"Section"},"relationships":{"children":{"data":[
     {"id":"e6a","type":"editorial-elements","attributes":{"name":"Coming Soon"},
      "relationships":{"contents":{"data":[{"id":"1000000104","type":"albums","attributes":{"name":"Soon Album"}}]}}},
     {"id":"e6b","type":"editorial-elements","attributes":{"name":"Daily Top 100"},
      "relationships":{"contents":{"data":[{"id":"pl.synth0102","type":"playlists","attributes":{"name":"Top 100: Testland"}}]}}}]}}}
  ]}}}]}}}]}"#;

/// `GET /v1/editorial/us/groupings?platform=web&name=radio`: a tab per audience (the
/// Subscriber tab is second), a carousel of live stations, On Air Now, episodes, curators.
const RADIO: &str = r#"{"data":[{"id":"900002","type":"groupings","attributes":{"name":"Radio"},
 "relationships":{"tabs":{"data":[
  {"id":"tabN","type":"editorial-elements","attributes":{"name":"Non Subscriber"},"relationships":{"children":{"data":[
    {"id":"n1","type":"editorial-elements","attributes":{"name":"Not For Us"},"relationships":{"contents":{"data":[
      {"id":"ra.9000000001","type":"stations","attributes":{"name":"Wrong Tab Station","playParams":{"format":"tracks"}}}]}}}]}}},
  {"id":"tabS","type":"editorial-elements","attributes":{"name":"Subscriber"},"relationships":{"children":{"data":[
    {"id":"r1","type":"editorial-elements","attributes":{"editorialElementKind":"316"},"relationships":{"children":{"data":[
      {"id":"r1a","type":"editorial-elements","attributes":{"designBadge":"EXCLUSIVE"},"relationships":{"contents":{"data":[
        {"id":"ra.9000000002","type":"stations","attributes":{"name":"Test One Radio","isLive":true,"kind":"streaming",
          "stationProviderName":"Test Provider","playParams":{"format":"stream","kind":"radioStation"}}}]}}},
      {"id":"r1b","type":"editorial-elements","attributes":{"designBadge":"NEW","designTag":"A brand-new test station."},"relationships":{"contents":{"data":[
        {"id":"ra.9000000003","type":"stations","attributes":{"name":"Test Hits","isLive":true,"editorialNotes":{"tagline":"Hits all day"},
          "playParams":{"format":"stream"}}}]}}}]}}},
    {"id":"r2","type":"editorial-elements","attributes":{"editorialElementKind":"488","title":"On Air Now"},"relationships":{"children":{"data":[
      {"id":"r2a","type":"editorial-elements","attributes":{"stationGlyph":{}},"relationships":{"contents":{"data":[
        {"id":"ra.9000000002","type":"stations","attributes":{"name":"Test One Radio","isLive":true,"playParams":{"format":"stream"}}}]}}},
      {"id":"r2b","type":"editorial-elements","attributes":{},"relationships":{"contents":{"data":[
        {"id":"ra.9000000004","type":"stations","attributes":{"name":"Test Country","isLive":true,"playParams":{"format":"stream"}}}]}}}]}}},
    {"id":"r3","type":"editorial-elements","attributes":{"name":"Latest Radio Episodes"},"relationships":{"contents":{"data":[
      {"id":"ra.9000000005","type":"stations","attributes":{"name":"Test Show Episode 12","isLive":false,"streamingRadioSubType":"Episode",
        "editorialNotes":{"short":"Test &amp; Show"},"playParams":{"format":"stream"}}}]}}},
    {"id":"r4","type":"editorial-elements","attributes":{"name":"All Shows"},"relationships":{"contents":{"data":[
      {"id":"9000000006","type":"apple-curators","attributes":{"name":"A Test Show"}}]}}},
    {"id":"r5","type":"editorial-elements","attributes":{"name":"Stations by Genre"},"relationships":{"contents":{"data":[
      {"id":"ra.9000000007","type":"stations","attributes":{"name":"Test Rock","kind":"editorial",
        "editorialNotes":{"short":"Rock, tested","tagline":"Test Rock"},"playParams":{"format":"tracks"}}}]}}}]}}}
 ]}}}]}"#;

/// `GET /v1/catalog/us/charts?types=songs,albums,playlists&with=dailyGlobalTopCharts,cityCharts`.
const CHARTS: &str = r#"{"results":{
  "albums":[{"chart":"most-played","name":"Top Albums","data":[{"id":"1000000201","type":"albums","attributes":{"name":"Chart Album"}}]}],
  "songs":[{"chart":"most-played","name":"Top Songs","next":"/v1/catalog/us/charts?offset=1","data":[
     {"id":"1000000202","type":"songs","attributes":{"name":"Chart Song","playParams":{"id":"1000000202","kind":"song"}}},
     {"id":"2000000201","type":"music-videos","attributes":{"name":"Chart Video"}}]}],
  "playlists":[{"chart":"most-played","data":[{"id":"pl.synth0201","type":"playlists","attributes":{"name":"Chart List"}}]}],
  "cityCharts":[{"chart":"city-top","name":"City Charts","data":[{"id":"pl.synth0202","type":"playlists","attributes":{"name":"Top 25: Test City"}}]}],
  "dailyGlobalTopCharts":[{"chart":"daily-global-top","name":"Daily Top 100","data":[{"id":"pl.synth0203","type":"playlists","attributes":{"name":"Top 100: Testland"}}]}],
  "musicVideos":[{"chart":"most-played","name":"Top Music Videos","data":[{"id":"2000000202","type":"music-videos"}]}]},
 "meta":{"results":{"order":["most-played:songs","city-top:cityCharts","daily-global-top:dailyGlobalTopCharts",
   "most-played:playlists","most-played:albums","bogus","gone:nothing"]}}}"#;

/// `GET /v1/catalog/us/artists/1000000300?views=...&extend=editorialNotes,artistBio`.
const ARTIST: &str = r#"{"data":[{"id":"1000000300","type":"artists",
  "attributes":{"name":"Test Artist Five","genreNames":["Synth Pop","Pop"],"editorialNotes":{"short":"Short <i>note</i>."},"artistBio":"Long bio."},
  "relationships":{"albums":{"data":[{"id":"1000000301","type":"albums"}]}},
  "views":{
   "top-songs":{"attributes":{"title":"Top Songs"},"data":[
     {"id":"1000000302","type":"songs","attributes":{"name":"Hit One","playParams":{"id":"1000000302","kind":"song"}}},
     {"id":"1000000303","type":"songs","attributes":{"name":"Hit Two","playParams":{"id":"1000000303","kind":"song"}}}]},
   "latest-release":{"attributes":{"title":"Latest Release"},"data":[{"id":"1000000304","type":"albums","attributes":{"name":"Newest"}}]},
   "featured-albums":{"attributes":{"title":"Essential Albums"},"data":[{"id":"1000000305","type":"albums","attributes":{"name":"Classic"}}]},
   "featured-playlists":{"attributes":{"title":"Artist Playlists"},"data":[{"id":"pl.synth0301","type":"playlists","attributes":{"name":"Essentials"}}]},
   "playlists":{"attributes":{"title":"Artist Playlists"},"data":[{"id":"pl.synth0301","type":"playlists","attributes":{"name":"Essentials"}}]},
   "top-music-videos":{"attributes":{"title":"Top Videos"},"data":[{"id":"2000000301","type":"music-videos"}]},
   "similar-artists":{"data":[{"id":"1000000306","type":"artists","attributes":{"name":"Test Artist Six"}}]},
   "radio-shows":{"attributes":{"title":"Radio Shows"},"data":[]}},
  "meta":{"views":{"order":["latest-release","top-songs","featured-albums","top-music-videos","featured-playlists","playlists",
    "radio-shows","similar-artists"]}}}]}"#;

/// `GET /v1/catalog/us/albums/1000000400?views=...&extend=editorialNotes`: a music video among
/// the tracks, a song not playable here, a `next` link (a long album), one empty view.
const ALBUM: &str = r#"{"data":[{"id":"1000000400","type":"albums",
  "attributes":{"name":"Test Album Six","artistName":"Test Artist Six","releaseDate":"2021-03-04","trackCount":3,
    "artwork":{"url":"https://example.invalid/a/{w}x{h}bb.jpg"},
    "editorialNotes":{"standard":"<p>First paragraph &amp; more.</p><p>Second<br>line.</p>","short":"Short."},
    "playParams":{"id":"1000000400","kind":"album"}},
  "relationships":{"artists":{"data":[{"id":"1000000306","type":"artists"}]},
    "tracks":{"next":"/v1/catalog/us/albums/1000000400/tracks?offset=300","data":[
      {"id":"1000000401","type":"songs","attributes":{"name":"Opener","trackNumber":1,"discNumber":1,"durationInMillis":200000,
        "playParams":{"id":"1000000401","kind":"song"}}},
      {"id":"2000000401","type":"music-videos","attributes":{"name":"Opener (Video)"}},
      {"id":"1000000402","type":"songs","attributes":{"name":"Not Here","trackNumber":2}}]}},
  "views":{
   "other-versions":{"attributes":{"title":"Other Versions"},"data":[{"id":"1000000403","type":"albums","attributes":{"name":"Test Album Six (Deluxe)"}}]},
   "more-by-artist":{"attributes":{"title":"More by Test Artist Six"},"data":[{"id":"1000000404","type":"albums","attributes":{"name":"Earlier"}}]},
   "appears-on":{"attributes":{"title":"Featured On"},"data":[{"id":"pl.synth0401","type":"playlists","attributes":{"name":"Test Hits"}}]},
   "you-might-also-like":{"attributes":{"title":"You Might Also Like"},"data":[]}},
  "meta":{"views":{"order":["other-versions","related-videos","more-by-artist","appears-on","you-might-also-like"]}}}]}"#;

/// `GET /v1/catalog/us/songs/1000000500/credits`.
const CREDITS: &str = r#"{"data":[
 {"id":"1-1","type":"role-categories","attributes":{"kind":"performer","title":"PERFORMING ARTISTS"},"relationships":{"credit-artists":{"data":[
   {"id":"c1","type":"credit-artists","attributes":{"name":"Test Singer","roleNames":["Lead Vocals","Producer"]}},
   {"id":"c2","type":"credit-artists","attributes":{"name":"Test Drummer","roleNames":["Drums"]}},
   {"id":"c3","type":"credit-artists","attributes":{"name":"Nobody Role"}}]}}},
 {"id":"1-2","type":"role-categories","attributes":{"kind":"producer","title":"PRODUCTION & ENGINEERING"},"relationships":{"credit-artists":{"data":[
   {"id":"c4","type":"credit-artists","attributes":{"name":"Test Producer","roleNames":["Producer"]}},
   {"id":"c1","type":"credit-artists","attributes":{"name":"Test Singer","roleNames":["Producer"]}},
   {"id":"c5","type":"credit-artists","attributes":{"roleNames":["Mixing Engineer"]}}]}}},
 {"id":"1-3","type":"role-categories","attributes":{"kind":"writer"},"relationships":{"credit-artists":{"data":"odd"}}}
]}"#;

// ---- Home --------------------------------------------------------------------------------------

#[test]
fn home_shelves_keep_apples_order_and_skip_what_cannot_be_shown() {
    let (shelves, recent) = shelves::recommendations(HOME).unwrap();
    assert_eq!(
        titles(&shelves),
        ["Playlists Made for You", "Recently Played", "Stations for You", "More Like Made Up Album", "Chill", "Moods", "Odd Items"],
        "empty groups and contents that are not a list are dropped; an untitled nested group takes its parent's title"
    );
    assert_eq!(counts(&shelves), [2, 3, 2, 2, 1, 1, 1]);
    assert_eq!(recent, Some(1));

    let Item::Playlist(mix) = &shelves[0].items[0] else { panic!("a playlist") };
    assert_eq!(mix.catalog_id.as_deref(), Some("pl.pm-synth0001"));
    assert_eq!(mix.library_id, None);
    assert_eq!(mix.name, "Synthetic Mix");
    assert_eq!(mix.curator.as_deref(), Some("Test Curator"));
    assert_eq!(mix.description.as_deref(), Some("Made for a test."));
    assert_eq!(mix.artwork.as_deref(), Some("https://example.invalid/mix/{w}x{h}bb.jpg"));

    assert_eq!(tags(&shelves[1]), ["album:1000000001", "station:ra.u-synthpersonal", "album:1000000002"]);
    let Item::Album(a) = &shelves[1].items[0] else { panic!("an album") };
    assert_eq!((a.name.as_str(), a.artist.as_str(), a.year, a.track_count), ("Made Up Album", "Test Artist One", Some(2019), Some(11)));
    let Item::Album(lib) = &shelves[1].items[2] else { panic!("a library album") };
    assert_eq!((lib.catalog_id.as_deref(), lib.library_id.as_deref()), (Some("1000000002"), Some("l.SynthLib")));
    let Item::Station(st) = &shelves[1].items[1] else { panic!("a station") };
    assert_eq!((st.name.as_str(), st.live), ("Test Station", false));

    assert_eq!(tags(&shelves[3]), ["album:1000000003", "song:1000000004"], "the video and the album with no id are skipped");
    let Item::Song(s) = &shelves[3].items[1] else { panic!("a song") };
    assert_eq!((s.name.as_str(), s.duration_ms), ("A Song", 180_000));
    assert_eq!(tags(&shelves[6]), ["album:1000000006"]);
}

#[test]
fn home_adds_recently_played_and_heavy_rotation_only_where_missing() {
    let shelf = |t: &str| Shelf { title: t.into(), items: vec![Item::Station(station("ra.1", false))] };
    let recent = vec![Item::Station(station("ra.2", false))];
    let heavy = vec![Item::Station(station("ra.3", false))];

    // Home has Recently Played (index 1): Heavy Rotation follows it.
    let p = shelves::home(vec![shelf("Top"), shelf("Recently Played"), shelf("Mood")], Some(1), recent.clone(), heavy.clone());
    assert_eq!(titles(&p.shelves), ["Top", "Recently Played", "Heavy Rotation", "Mood"]);
    assert_eq!(p.title, "Home");

    // Home lacks it: both go after the first shelf, the recently played items in them.
    let p = shelves::home(vec![shelf("Top"), shelf("Mood")], None, recent.clone(), heavy.clone());
    assert_eq!(titles(&p.shelves), ["Top", "Recently Played", "Heavy Rotation", "Mood"]);
    assert_eq!(tags(&p.shelves[1]), ["station:ra.2"]);

    // A Heavy Rotation shelf already there is not repeated; empty extras add nothing.
    let p = shelves::home(vec![shelf("Heavy Rotation")], None, Vec::new(), heavy.clone());
    assert_eq!(titles(&p.shelves), ["Heavy Rotation"]);
    let p = shelves::home(Vec::new(), None, Vec::new(), Vec::new());
    assert!(p.shelves.is_empty());
    // Nothing from the recommendations: the lists alone make the page.
    let p = shelves::home(Vec::new(), None, recent, heavy);
    assert_eq!(titles(&p.shelves), ["Recently Played", "Heavy Rotation"]);
    // A stale index past the end is ignored.
    let p = shelves::home(vec![shelf("Top")], Some(7), Vec::new(), vec![Item::Station(station("ra.4", false))]);
    assert_eq!(titles(&p.shelves), ["Top", "Heavy Rotation"]);
}

/// The largest Home plausible: 30 shelves of 50 items of every kind (the live Home has 20
/// shelves of at most 12). Checked for correctness item by item; the clock bound is loose.
#[test]
fn a_home_of_30_shelves_of_50_items_maps_every_item_in_order() {
    let item = |g: usize, i: usize| -> String {
        let n = 1_000_000_000 + g * 100 + i;
        match i % 5 {
            0 => format!(r#"{{"id":"{n}","type":"songs","attributes":{{"name":"Song {g}-{i}","artistName":"Test Artist","durationInMillis":200000,"playParams":{{"id":"{n}","kind":"song"}}}}}}"#),
            1 => format!(r#"{{"id":"{n}","type":"albums","attributes":{{"name":"Album {g}-{i}","artistName":"Test Artist","releaseDate":"2020-01-01","artwork":{{"url":"https://example.invalid/{n}/{{w}}x{{h}}bb.jpg"}}}}}}"#),
            2 => format!(r#"{{"id":"pl.synth{n}","type":"playlists","attributes":{{"name":"List {g}-{i}","curatorName":"Test Curator"}}}}"#),
            3 => format!(r#"{{"id":"ra.{n}","type":"stations","attributes":{{"name":"Station {g}-{i}","playParams":{{"format":"tracks"}}}}}}"#),
            _ => format!(r#"{{"id":"{n}","type":"artists","attributes":{{"name":"Artist {g}-{i}"}}}}"#),
        }
    };
    let groups: Vec<String> = (0..30)
        .map(|g| {
            let items: Vec<String> = (0..50).map(|i| item(g, i)).collect();
            format!(
                r#"{{"id":"6-g{g}","type":"personal-recommendation","attributes":{{"kind":"music-recommendations","title":{{"stringForDisplay":"Shelf {g:02}"}}}},"relationships":{{"contents":{{"data":[{}]}}}}}}"#,
                items.join(",")
            )
        })
        .collect();
    let body = format!(r#"{{"data":[{}]}}"#, groups.join(","));

    let t = Instant::now();
    let (shelves, recent) = shelves::recommendations(&body).unwrap();
    let page = shelves::home(shelves, recent, Vec::new(), Vec::new());
    let elapsed = t.elapsed();

    assert_eq!(page.shelves.len(), 30);
    for (g, shelf) in page.shelves.iter().enumerate() {
        assert_eq!(shelf.title, format!("Shelf {g:02}"));
        assert_eq!(shelf.items.len(), 50, "shelf {g}");
        for (i, it) in shelf.items.iter().enumerate() {
            let n = 1_000_000_000 + g * 100 + i;
            let want = match i % 5 {
                0 => format!("song:{n}"),
                1 => format!("album:{n}"),
                2 => format!("playlist:pl.synth{n}"),
                3 => format!("station:ra.{n}"),
                _ => format!("artist:{n}"),
            };
            assert_eq!(tag(it), want);
        }
    }
    let Item::Album(a) = &page.shelves[29].items[46] else { panic!("an album") };
    assert_eq!(a.name, "Album 29-46");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

// ---- New and Radio -----------------------------------------------------------------------------

#[test]
fn new_reads_the_carousel_shelves_and_sections() {
    let shelves = shelves::editorial_shelves(NEW).unwrap();
    assert_eq!(titles(&shelves), ["Featured", "Best New Songs", "Coming Soon", "Daily Top 100"]);
    assert_eq!(tags(&shelves[0]), ["album:1000000101", "playlist:pl.synth0101"], "the interview video card is skipped");
    assert_eq!(tags(&shelves[1]), ["song:1000000102", "song:1000000103"]);
    let Item::Playlist(p) = &shelves[3].items[0] else { panic!("a playlist") };
    assert_eq!(p.name, "Top 100: Testland");
}

#[test]
fn radio_reads_the_subscriber_tab_and_tells_live_from_algorithmic() {
    let shelves = shelves::editorial_shelves(RADIO).unwrap();
    assert_eq!(titles(&shelves), ["Live Radio", "On Air Now", "Latest Radio Episodes", "Stations by Genre"]);
    assert_eq!(tags(&shelves[0]), ["station:ra.9000000002", "station:ra.9000000003"]);

    let st = |s: &Shelf, i: usize| match &s.items[i] {
        Item::Station(st) => st.clone(),
        other => panic!("not a station: {other:?}"),
    };
    let one = st(&shelves[0], 0);
    assert!(one.live);
    assert_eq!(one.subtitle, "Live \u{b7} Test Provider");
    assert_eq!(st(&shelves[0], 1).subtitle, "Live \u{b7} Hits all day");
    assert_eq!(st(&shelves[1], 1).subtitle, "Live");
    // An episode is a radio show item (it plays on its own, see crate::radio), not a station.
    let Item::Show(episode) = &shelves[2].items[0] else { panic!("not an episode: {:?}", shelves[2].items[0]) };
    assert!(episode.episode);
    assert_eq!(episode.subtitle, "Test & Show");
    let rock = st(&shelves[3], 0);
    assert!(!rock.live);
    assert_eq!((rock.name.as_str(), rock.subtitle.as_str()), ("Test Rock", "Test Rock"));
}

#[test]
fn radio_page_puts_stations_for_you_after_the_first_shelf_personal_first() {
    let editorial = shelves::editorial_shelves(RADIO).unwrap();
    let (home, recent_at) = shelves::recommendations(HOME).unwrap();
    let recommended = shelves::recommended_stations(&home, recent_at);
    assert_eq!(recommended.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["ra.1000000010", "ra.u-synthpersonal"]);

    let personal = vec![station("ra.u-synthpersonal", false)];
    let live = vec![station("ra.never", true)];
    let page = shelves::radio(editorial, personal, recommended, live);
    assert_eq!(page.title, "Radio");
    assert_eq!(titles(&page.shelves), ["Live Radio", "Stations for You", "On Air Now", "Latest Radio Episodes", "Stations by Genre"]);
    assert_eq!(tags(&page.shelves[1]), ["station:ra.u-synthpersonal", "station:ra.1000000010"], "personal first, no repeats");
    assert!(!tags(&page.shelves[0]).contains(&"station:ra.never".to_string()), "live list unused: the editorial page had live stations");

    // The editorial page failed: the live list comes first, then Stations for You.
    let page = shelves::radio(Vec::new(), vec![station("ra.u-p", false)], Vec::new(), vec![station("ra.live1", true)]);
    assert_eq!(titles(&page.shelves), ["Live Radio", "Stations for You"]);
    assert_eq!(tags(&page.shelves[0]), ["station:ra.live1"]);
    // Nothing at all: an empty page.
    assert!(shelves::radio(Vec::new(), Vec::new(), Vec::new(), Vec::new()).shelves.is_empty());
}

#[test]
fn station_lists_and_relationships_map_to_stations() {
    let list = r#"{"data":[
        {"id":"ra.u-synthpersonal","type":"stations","attributes":{"name":"Test Station","isLive":false,"playParams":{"format":"tracks"},
          "artwork":{"url":"https://example.invalid/st/{w}x{h}bb.jpg"}}},
        {"id":"1","type":"songs"},
        {"type":"stations","attributes":{"name":"No Id"}}],
        "meta":{"filters":{"identity":{"personal":[{"id":"ra.u-synthpersonal","type":"stations"}]}}}}"#;
    let s = shelves::stations(list).unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!(
        s[0],
        Station {
            id: "ra.u-synthpersonal".into(),
            name: "Test Station".into(),
            subtitle: String::new(),
            live: false,
            artwork: Some("https://example.invalid/st/{w}x{h}bb.jpg".into()),
        }
    );
    // `songs/{id}/station`, and a song carrying it (`?include=station`).
    let rel = r#"{"data":[{"id":"ra.1000000600","type":"stations","attributes":{"name":"Song Station"}}]}"#;
    assert_eq!(shelves::first_station(rel).unwrap().map(|s| s.id), Some("ra.1000000600".into()));
    let inc = r#"{"data":[{"id":"1000000600","type":"songs","relationships":{"station":{"data":[{"id":"ra.1000000601","type":"stations"}]}}}]}"#;
    assert_eq!(shelves::first_station(inc).unwrap().map(|s| s.id), Some("ra.1000000601".into()));
    assert_eq!(shelves::first_station(r#"{"data":[]}"#).unwrap(), None);
    // An album's artists: the first artist's id.
    let artists = r#"{"data":[{"id":"x","type":"genres"},{"id":"1000000602","type":"artists"},{"id":"1000000603","type":"artists"}]}"#;
    assert_eq!(shelves::first_id(artists, "artists").unwrap().as_deref(), Some("1000000602"));
    assert_eq!(shelves::first_id(artists, "songs").unwrap(), None);
}

// ---- Charts ------------------------------------------------------------------------------------

#[test]
fn charts_follow_apples_order_with_default_titles() {
    let page = shelves::charts(CHARTS).unwrap();
    assert_eq!(page.title, "Charts");
    assert_eq!(titles(&page.shelves), ["Top Songs", "City Charts", "Daily Top 100", "Top Playlists", "Top Albums"]);
    assert_eq!(tags(&page.shelves[0]), ["song:1000000202"], "the video is skipped");
    assert_eq!(tags(&page.shelves[2]), ["playlist:pl.synth0203"]);

    // Without an order: songs, albums, playlists, daily, city.
    let mut v: serde_json::Value = serde_json::from_str(CHARTS).unwrap();
    v.as_object_mut().unwrap().remove("meta");
    let page = shelves::charts(&v.to_string()).unwrap();
    assert_eq!(titles(&page.shelves), ["Top Songs", "Top Albums", "Top Playlists", "Daily Top 100", "City Charts"]);
}

// ---- artist and album pages --------------------------------------------------------------------

#[test]
fn artist_page_has_views_in_order_without_repeats_or_videos() {
    let page = shelves::artist_page(ARTIST).unwrap();
    assert_eq!(page.title, "Test Artist Five");
    assert_eq!(page.subtitle, "Synth Pop");
    assert_eq!(page.notes, "Short note.");
    assert_eq!(titles(&page.shelves), ["Latest Release", "Top Songs", "Essential Albums", "Artist Playlists", "Similar Artists"]);
    assert_eq!(tags(&page.shelves[1]), ["song:1000000302", "song:1000000303"]);
    assert_eq!(tags(&page.shelves[4]), ["artist:1000000306"]);

    // No editorial notes: the biography.
    let bio_only = ARTIST.replace(r#""editorialNotes":{"short":"Short <i>note</i>."},"#, "");
    assert_eq!(shelves::artist_page(&bio_only).unwrap().notes, "Long bio.");
    // No meta order: the views in the order asked for.
    let unordered = ARTIST.replace(r#""meta":"#, r#""ignored":"#);
    let page = shelves::artist_page(&unordered).unwrap();
    assert_eq!(titles(&page.shelves), ["Latest Release", "Top Songs", "Essential Albums", "Artist Playlists", "Similar Artists"]);
}

#[test]
fn album_page_has_the_album_its_tracks_notes_and_extras() {
    let a = shelves::album_page(ALBUM).unwrap();
    assert_eq!(a.album.catalog_id.as_deref(), Some("1000000400"));
    assert_eq!((a.album.name.as_str(), a.album.artist.as_str(), a.album.year, a.album.track_count), ("Test Album Six", "Test Artist Six", Some(2021), Some(3)));
    assert_eq!(a.album.artwork.as_deref(), Some("https://example.invalid/a/{w}x{h}bb.jpg"));
    let tracks: Vec<(Option<&str>, &str)> = a.tracks.iter().map(|s| (s.catalog_id.as_deref(), s.name.as_str())).collect();
    assert_eq!(tracks, [(Some("1000000401"), "Opener"), (None, "Not Here")], "in order, the video skipped, the unplayable song kept");
    assert!(a.more_tracks);
    assert_eq!(a.page.title, "Test Album Six");
    assert_eq!(a.page.subtitle, "Test Artist Six \u{b7} 2021");
    assert_eq!(a.page.notes, "First paragraph & more.\nSecond\nline.");
    assert_eq!(titles(&a.page.shelves), ["Other Versions", "More by Test Artist Six", "Featured On"]);

    // A short album (no next link), no year, no notes.
    let short = ALBUM
        .replace(r#""next":"/v1/catalog/us/albums/1000000400/tracks?offset=300","#, "")
        .replace(r#""releaseDate":"2021-03-04","#, "")
        .replace(r#""editorialNotes":{"standard":"<p>First paragraph &amp; more.</p><p>Second<br>line.</p>","short":"Short."},"#, "");
    let a = shelves::album_page(&short).unwrap();
    assert!(!a.more_tracks);
    assert_eq!(a.page.subtitle, "Test Artist Six");
    assert_eq!(a.page.notes, "");
}

#[test]
fn artist_and_album_answers_without_one_are_errors_not_panics() {
    for body in ["", "<html>", "null", "[]", "{}", r#"{"data":[]}"#, r#"{"data":null}"#, r#"{"data":[1]}"#, r#"{"data":["x"]}"#] {
        assert!(shelves::artist_page(body).is_err(), "{body}");
        assert!(shelves::album_page(body).is_err(), "{body}");
    }
    // Something there but not an album.
    assert!(shelves::album_page(r#"{"data":[{"id":"1","type":"songs"}]}"#).is_err());
    // An artist with nothing but an id: an empty page, not an error.
    let page = shelves::artist_page(r#"{"data":[{"id":"1","type":"artists"}]}"#).unwrap();
    assert!(page.title.is_empty() && page.shelves.is_empty());
    // Views that are not an object.
    let page = shelves::artist_page(r#"{"data":[{"id":"1","type":"artists","attributes":{"name":"N"},"views":[1,2]}]}"#).unwrap();
    assert_eq!(page.title, "N");
    assert!(page.shelves.is_empty());
}

// ---- library lists -------------------------------------------------------------------------------

#[test]
fn recently_added_pages_map_items_and_their_next_offset() {
    let body = r#"{"next":"/v1/me/library/recently-added?offset=25","data":[
        {"id":"l.SynthA","type":"library-albums","attributes":{"name":"Added Album","artistName":"Test Artist","dateAdded":"2026-12-01T00:00:00Z",
          "playParams":{"id":"l.SynthA","isLibrary":true,"kind":"album"}},
         "relationships":{"catalog":{"data":[{"id":"1000000700","type":"albums"}]}}},
        {"id":"p.SynthB","type":"library-playlists","attributes":{"name":"Added List","canEdit":true}},
        {"id":"x","type":"library-music-videos"}]}"#;
    let page = shelves::items_page(body).unwrap();
    assert_eq!((page.raw, page.next), (3, Some(25)));
    assert_eq!(page.items.iter().map(tag).collect::<Vec<_>>(), ["album:1000000700", "playlist:p.SynthB"]);
    let Item::Album(a) = &page.items[0] else { panic!("an album") };
    assert_eq!((a.library_id.as_deref(), a.date_added.as_deref()), (Some("l.SynthA"), Some("2026-12-01T00:00:00Z")));
    let Item::Playlist(p) = &page.items[1] else { panic!("a playlist") };
    assert!(p.can_edit);
    // The last page.
    let last = shelves::items_page(r#"{"data":[]}"#).unwrap();
    assert_eq!((last.raw, last.next, last.items.len()), (0, None, 0));
}

#[test]
fn library_artists_carry_their_catalogue_id_and_sort_by_name() {
    let body = r#"{"next":"/v1/me/library/artists?offset=3","data":[
        {"id":"r.SynthA","type":"library-artists","attributes":{"name":"beta Band"},
         "relationships":{"catalog":{"data":[{"id":"1000000800","type":"artists"}]}}},
        {"id":"r.SynthB","type":"library-artists","attributes":{"name":"Alpha"}},
        {"id":"r.SynthC","type":"library-artists","attributes":{"name":"alpha"},"relationships":{"catalog":{"data":[]}}}],
        "meta":{"total":399}}"#;
    let page = artists_page(body).unwrap();
    assert_eq!((page.next, page.total), (Some(3), Some(399)));
    let mut artists = page.items;
    assert_eq!(
        artists[0],
        Artist { catalog_id: Some("1000000800".into()), library_id: Some("r.SynthA".into()), name: "beta Band".into(), artwork: None }
    );
    shelves::sort_artists(&mut artists);
    let order: Vec<(&str, Option<&str>)> = artists.iter().map(|a| (a.name.as_str(), a.library_id.as_deref())).collect();
    assert_eq!(order, [("Alpha", Some("r.SynthB")), ("alpha", Some("r.SynthC")), ("beta Band", Some("r.SynthA"))], "case ignored, ties stable");
    assert_eq!(artists[1].catalog_id, None);
}

/// A library far past the live one (399 artists): 5,000 artists in 50 pages parse and sort
/// correctly; the clock bound is loose.
#[test]
fn five_thousand_library_artists_parse_and_sort() {
    let t = Instant::now();
    let mut all = Vec::new();
    for page in 0..50 {
        let items: Vec<String> = (0..100)
            .map(|i| {
                let n = page * 100 + i;
                // Names in a scrambled order, so the sort has work to do.
                let key = (n * 7919) % 5000;
                format!(
                    r#"{{"id":"r.Synth{n:05}","type":"library-artists","attributes":{{"name":"Artist {key:05}"}},"relationships":{{"catalog":{{"data":[{{"id":"{}","type":"artists"}}]}}}}}}"#,
                    1_000_000 + n
                )
            })
            .collect();
        let body = format!(r#"{{"data":[{}],"meta":{{"total":5000}}}}"#, items.join(","));
        all.extend(artists_page(&body).unwrap().items);
    }
    shelves::sort_artists(&mut all);
    let elapsed = t.elapsed();
    assert_eq!(all.len(), 5000);
    assert!(all.windows(2).all(|w| w[0].name.to_lowercase() <= w[1].name.to_lowercase()));
    assert_eq!(all[0].name, "Artist 00000");
    assert!(all.iter().all(|a| a.catalog_id.is_some()));
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

#[test]
fn made_for_you_joins_the_library_mixes_and_homes_without_repeats() {
    let (mut home, _) = shelves::recommendations(HOME).unwrap();
    home.push(Shelf {
        title: "Other".into(),
        items: vec![
            Item::Playlist(Playlist { catalog_id: Some("pl.pm-synth0009".into()), name: "Late Mix".into(), ..Playlist::default() }),
            Item::Playlist(Playlist { catalog_id: Some("pl.synth0010".into()), name: "Not A Mix".into(), ..Playlist::default() }),
        ],
    });
    let library = vec![Playlist {
        library_id: Some("p.SynthMfy".into()),
        catalog_id: Some("pl.pm-synth0001".into()),
        name: "Synthetic Mix".into(),
        ..Playlist::default()
    }];
    let mfy = shelves::made_for_you(library, &home);
    let names: Vec<&str> = mfy.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["Synthetic Mix", "Second Mix", "Late Mix"]);
    assert_eq!(mfy[0].library_id.as_deref(), Some("p.SynthMfy"), "the library copy wins");
    assert!(shelves::made_for_you(Vec::new(), &[]).is_empty());
}

// ---- ratings, credits, links, station songs, created playlists -----------------------------------

#[test]
fn ratings_read_as_favourite_suggest_less_or_none() {
    let r = |v: &str| shelves::rating(&format!(r#"{{"data":[{{"id":"1000000900","type":"ratings","attributes":{{"value":{v}}}}}]}}"#)).unwrap();
    assert_eq!(r("1"), Rating::Love);
    assert_eq!(r("-1"), Rating::Dislike);
    assert_eq!(r("\"1\""), Rating::Love);
    assert_eq!(r("0"), Rating::None);
    assert_eq!(r("null"), Rating::None);
    assert_eq!(r("true"), Rating::None);
    assert_eq!(shelves::rating(r#"{"data":[]}"#).unwrap(), Rating::None, "unrated");
    assert_eq!(shelves::rating("{}").unwrap(), Rating::None);
    assert!(shelves::rating("not json").is_err());
}

#[test]
fn credits_group_people_by_role() {
    let c = shelves::credits(CREDITS).unwrap();
    let want = [
        ("Lead Vocals", vec!["Test Singer"]),
        ("Producer", vec!["Test Singer", "Test Producer"]),
        ("Drums", vec!["Test Drummer"]),
        ("Performing Artists", vec!["Nobody Role"]),
    ];
    let want: Vec<Credit> =
        want.into_iter().map(|(r, n)| Credit { role: r.into(), names: n.into_iter().map(String::from).collect() }).collect();
    assert_eq!(c, want);
}

#[test]
fn song_links_are_the_first_artist_and_album() {
    let body = r#"{"data":[{"id":"1000000500","type":"songs","attributes":{"name":"Linked"},"relationships":{
        "albums":{"data":[{"id":"1000000501","type":"albums"}]},
        "artists":{"data":[{"id":"r.x","type":"library-artists"},{"id":"1000000502","type":"artists"},{"id":"1000000503","type":"artists"}]}}}]}"#;
    assert_eq!(shelves::song_links(body).unwrap(), (Some("1000000502".into()), Some("1000000501".into())));
    let bare = r#"{"data":[{"id":"1000000500","type":"songs"}]}"#;
    assert_eq!(shelves::song_links(bare).unwrap(), (None, None));
    let untyped = r#"{"data":[{"relationships":{"albums":{"data":[{"id":"1000000504"}]}}}]}"#;
    assert_eq!(shelves::song_links(untyped).unwrap(), (None, Some("1000000504".into())));
}

#[test]
fn station_songs_and_created_playlists_map() {
    let next = r#"{"data":[
        {"id":"1000001001","type":"songs","attributes":{"name":"Station Song","artistName":"Test Artist","durationInMillis":201000,
          "playParams":{"id":"1000001001","kind":"song"}}},
        {"id":"2000001001","type":"music-videos","attributes":{"name":"A Video"}},
        {"id":"1000001002","type":"songs","attributes":{"name":"Second","playParams":{"id":"1000001002","kind":"song"}}}]}"#;
    let songs = shelves::songs(next).unwrap();
    assert_eq!(songs.iter().map(|s| s.catalog_id.as_deref().unwrap_or("")).collect::<Vec<_>>(), ["1000001001", "1000001002"]);
    assert_eq!(songs[0].duration_ms, 201_000);
    assert!(shelves::songs(r#"{"data":[]}"#).unwrap().is_empty());

    let created = r#"{"data":[{"id":"p.SynthNew","type":"library-playlists","attributes":{"name":"New List","canEdit":true,
        "description":{"standard":"For tests"},"playParams":{"id":"p.SynthNew","isLibrary":true,"kind":"playlist"}}}]}"#;
    let p = shelves::created_playlist(created).unwrap();
    assert_eq!((p.library_id.as_deref(), p.name.as_str(), p.can_edit), (Some("p.SynthNew"), "New List", true));
    assert_eq!(p.description.as_deref(), Some("For tests"));
    assert_eq!(shelves::created_playlist(""), None);
    assert_eq!(shelves::created_playlist(r#"{"data":[]}"#), None);
}

// ---- odd answers -------------------------------------------------------------------------------

#[test]
fn odd_answers_are_empty_or_errors_never_panics() {
    let odd = [
        "null",
        "[]",
        "{}",
        "1",
        r#""text""#,
        r#"{"data":null}"#,
        r#"{"data":{}}"#,
        r#"{"data":[1,"x",null,[],{}]}"#,
        r#"{"data":[{"type":"albums"}]}"#,
        r#"{"data":[{"type":"stations","id":7,"attributes":{"name":[1],"isLive":"yes","playParams":"x","artwork":{"url":5}}}]}"#,
        r#"{"data":[{"relationships":{"tabs":{"data":[{"relationships":{"children":{"data":[1,{"attributes":{"name":3}}]}}}]}}}]}"#,
        r#"{"data":[{"relationships":{"contents":{"data":"x"},"recommendations":{"data":[null,{"relationships":5}]}}}]}"#,
        r#"{"results":[],"meta":{"results":{"order":"x"}}}"#,
        r#"{"results":{"songs":{"chart":"x"},"albums":[null,1,{"data":7}]},"meta":{"results":{"order":[1,"a:b",null]}}}"#,
        r#"{"data":[{"relationships":{"credit-artists":{"data":[1,{"attributes":{"name":5,"roleNames":"x"}}]}}}]}"#,
    ];
    for body in odd {
        let (home, _) = shelves::recommendations(body).unwrap();
        assert!(home.iter().all(|s| !s.items.is_empty()), "{body}");
        assert!(shelves::editorial_shelves(body).unwrap().iter().all(|s| !s.items.is_empty()), "{body}");
        assert!(shelves::charts(body).unwrap().shelves.iter().all(|s| !s.items.is_empty()), "{body}");
        let _ = shelves::items_page(body).unwrap();
        let _ = shelves::stations(body).unwrap();
        let _ = shelves::first_station(body).unwrap();
        let _ = shelves::first_id(body, "artists").unwrap();
        assert_eq!(shelves::rating(body).unwrap(), Rating::None, "{body}");
        let _ = shelves::credits(body).unwrap();
        let _ = shelves::song_links(body).unwrap();
        let _ = shelves::songs(body);
        let _ = shelves::created_playlist(body);
        let _ = shelves::artist_page(body);
        let _ = shelves::album_page(body);
    }
    for bad in ["", "not json", "<html></html>", "{", r#"{"data":[}"#] {
        assert!(shelves::recommendations(bad).is_err(), "{bad}");
        assert!(shelves::editorial_shelves(bad).is_err(), "{bad}");
        assert!(shelves::charts(bad).is_err(), "{bad}");
        assert!(shelves::items_page(bad).is_err(), "{bad}");
        assert!(shelves::stations(bad).is_err(), "{bad}");
        assert!(shelves::first_station(bad).is_err(), "{bad}");
        assert!(shelves::credits(bad).is_err(), "{bad}");
        assert!(shelves::song_links(bad).is_err(), "{bad}");
        assert!(shelves::songs(bad).is_err(), "{bad}");
    }
    // A station with odd scalars still maps, with what could be read.
    let s = shelves::stations(odd[9]).unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!((s[0].id.as_str(), s[0].name.as_str(), s[0].live, s[0].artwork.as_deref()), ("7", "", false, None));
}

#[test]
fn deeply_nested_groups_stop_at_a_depth_without_overflowing() {
    // 25 levels of editorial elements and of nested recommendation groups (4 JSON levels each,
    // under serde_json's own limit of 128), items at every level: the shallow levels are read,
    // the rest left alone.
    let mut el = String::from(r#"{"attributes":{"name":"Bottom"},"relationships":{"contents":{"data":[{"id":"1","type":"albums"}]}}}"#);
    let mut group = String::from(r#"{"attributes":{"title":"Bottom"},"relationships":{"contents":{"data":[{"id":"1","type":"albums"}]}}}"#);
    for depth in 0..25 {
        el = format!(
            r#"{{"attributes":{{"name":"Level {depth}"}},"relationships":{{"contents":{{"data":[{{"id":"{depth}","type":"albums"}}]}},"children":{{"data":[{el}]}}}}}}"#
        );
        group = format!(
            r#"{{"attributes":{{"title":"Level {depth}"}},"relationships":{{"contents":{{"data":[{{"id":"{depth}","type":"albums"}}]}},"recommendations":{{"data":[{group}]}}}}}}"#
        );
    }
    let editorial = shelves::editorial_shelves(&format!(r#"{{"data":[{{"relationships":{{"tabs":{{"data":[{el}]}}}}}}]}}"#)).unwrap();
    assert!(!editorial.is_empty() && editorial.len() <= 10, "{}", editorial.len());
    assert_eq!(editorial[0].title, "Level 24");
    let (home, _) = shelves::recommendations(&format!(r#"{{"data":[{group}]}}"#)).unwrap();
    assert!(!home.is_empty() && home.len() <= 10, "{}", home.len());
}

// ---- plain text ----------------------------------------------------------------------------------

#[test]
fn editorial_html_becomes_plain_text() {
    assert_eq!(plain_text("<p>One &amp; two.</p><p>Three<br>four<br/>five</p>"), "One & two.\nThree\nfour\nfive");
    assert_eq!(
        plain_text("a < b &amp; c &unknown; &#233; &#xE9; <b>bold</b><br/>next\n\n\n\nlast &#0; &"),
        "a < b & c &unknown; \u{e9} \u{e9} bold\nnext\n\nlast &#0; &"
    );
    assert_eq!(plain_text("  <i>Spaced</i>  \r\n\r\n\r\n  out  "), "Spaced\n\n  out");
    assert_eq!(plain_text(""), "");
    assert_eq!(plain_text("<"), "<");
    assert_eq!(plain_text("<unclosed"), "<unclosed");
    assert_eq!(plain_text("&#x110000; &#99999999999; &;"), "&#x110000; &#99999999999; &;");
    assert_eq!(plain_text("\u{e9}<br>\u{1f3b5}&quot;x&quot;&apos;&lt;&gt;&nbsp;"), "\u{e9}\n\u{1f3b5}\"x\"'<>");
}

// ---- share links ---------------------------------------------------------------------------------

#[test]
fn share_links_need_a_catalogue_id_and_a_storefront() {
    let s = Item::Song(song(Some("1000000001"), Some("i.SynthSong")));
    assert_eq!(share_url(&s, "us").as_deref(), Some("https://music.apple.com/us/song/1000000001"));
    assert_eq!(share_url(&s, " AU ").as_deref(), Some("https://music.apple.com/au/song/1000000001"));
    for sf in ["", "usa", "u1", "u", "../"] {
        assert_eq!(share_url(&s, sf), None, "{sf:?}");
    }
    assert_eq!(share_url(&Item::Song(song(None, Some("i.SynthUpload"))), "us"), None, "an upload has no public link");

    let album = Item::Album(Album { catalog_id: Some("1000000002".into()), ..Album::default() });
    assert_eq!(share_url(&album, "gb").as_deref(), Some("https://music.apple.com/gb/album/1000000002"));
    let lib_album = Item::Album(Album { library_id: Some("l.Synth".into()), ..Album::default() });
    assert_eq!(share_url(&lib_album, "gb"), None);
    let pl = Item::Playlist(Playlist { catalog_id: Some("pl.u-SynthShared".into()), library_id: Some("p.Synth".into()), ..Playlist::default() });
    assert_eq!(share_url(&pl, "us").as_deref(), Some("https://music.apple.com/us/playlist/pl.u-SynthShared"));
    let own = Item::Playlist(Playlist { library_id: Some("p.Synth".into()), ..Playlist::default() });
    assert_eq!(share_url(&own, "us"), None);
    let artist = Item::Artist(Artist { catalog_id: Some("1000000003".into()), ..Artist::default() });
    assert_eq!(share_url(&artist, "us").as_deref(), Some("https://music.apple.com/us/artist/1000000003"));
    let st = Item::Station(station("ra.1000000004", false));
    assert_eq!(share_url(&st, "us").as_deref(), Some("https://music.apple.com/us/station/ra.1000000004"));
    let bad = Item::Album(Album { catalog_id: Some("../../x".into()), ..Album::default() });
    assert_eq!(share_url(&bad, "us"), None, "an id that is not an Apple id makes no link");
}

// ---- write requests (built and inspected, never sent) ------------------------------------------

#[test]
fn rating_requests_put_a_rating_or_delete_it() {
    let s = Item::Song(song(Some("1000000001"), Some("i.SynthSong")));
    assert_eq!(
        rate_request(&s, Rating::Love).unwrap(),
        Request {
            method: Method::Put,
            path: "/v1/me/ratings/songs/1000000001".into(),
            query: vec![],
            body: Some(json!({"type": "rating", "attributes": {"value": 1}})),
        }
    );
    let r = rate_request(&s, Rating::Dislike).unwrap();
    assert_eq!((r.method, r.body), (Method::Put, Some(json!({"type": "rating", "attributes": {"value": -1}}))));
    assert_eq!(
        rate_request(&s, Rating::None).unwrap(),
        Request { method: Method::Delete, path: "/v1/me/ratings/songs/1000000001".into(), query: vec![], body: None }
    );
    // A library-only song, a library album, a catalogue playlist, a station.
    assert_eq!(rate_request(&Item::Song(song(None, Some("i.SynthUpload"))), Rating::Love).unwrap().path, "/v1/me/ratings/library-songs/i.SynthUpload");
    let album = Item::Album(Album { library_id: Some("l.Synth".into()), ..Album::default() });
    assert_eq!(rate_request(&album, Rating::Love).unwrap().path, "/v1/me/ratings/library-albums/l.Synth");
    let pl = Item::Playlist(Playlist { catalog_id: Some("pl.synth01".into()), library_id: Some("p.Synth".into()), ..Playlist::default() });
    assert_eq!(rate_request(&pl, Rating::Dislike).unwrap().path, "/v1/me/ratings/playlists/pl.synth01");
    assert_eq!(rate_request(&Item::Station(station("ra.1000000004", false)), Rating::Love).unwrap().path, "/v1/me/ratings/stations/ra.1000000004");
    // Refused before anything is built.
    assert!(rate_request(&Item::Artist(Artist::default()), Rating::Love).is_err());
    assert!(rate_request(&Item::Song(song(None, None)), Rating::Love).is_err());
    assert!(rate_request(&Item::Song(song(Some("../me"), None)), Rating::Love).is_err());
    assert!(rate_request(&Item::Station(station("", false)), Rating::None).is_err());
}

#[test]
fn library_add_and_delete_requests() {
    let cat_song = Item::Song(song(Some("1000000001"), None));
    assert_eq!(
        add_to_library_request(&cat_song).unwrap(),
        Request {
            method: Method::Post,
            path: "/v1/me/library".into(),
            query: vec![("ids[songs]".into(), "1000000001".into())],
            body: None,
        }
    );
    let album = Item::Album(Album { catalog_id: Some("1000000002".into()), library_id: Some("l.Synth".into()), ..Album::default() });
    assert_eq!(add_to_library_request(&album).unwrap().query, [("ids[albums]".to_string(), "1000000002".to_string())], "fills a partly added album");
    let pl = Item::Playlist(Playlist { catalog_id: Some("pl.synth01".into()), ..Playlist::default() });
    assert_eq!(add_to_library_request(&pl).unwrap().query, [("ids[playlists]".to_string(), "pl.synth01".to_string())]);
    assert!(add_to_library_request(&Item::Song(song(Some("1000000001"), Some("i.Synth")))).is_err(), "already in the library");
    assert!(add_to_library_request(&Item::Song(song(None, Some("i.Synth")))).is_err());
    assert!(add_to_library_request(&Item::Station(station("ra.1", false))).is_err());
    assert!(add_to_library_request(&Item::Artist(Artist { catalog_id: Some("1".into()), ..Artist::default() })).is_err());

    let lib_song = Item::Song(song(Some("1000000001"), Some("i.SynthSong")));
    assert_eq!(
        delete_from_library_request(&lib_song).unwrap(),
        Request { method: Method::Delete, path: "/v1/me/library/songs/i.SynthSong".into(), query: vec![], body: None }
    );
    assert_eq!(delete_from_library_request(&album).unwrap().path, "/v1/me/library/albums/l.Synth");
    let own = Item::Playlist(Playlist { library_id: Some("p.Synth".into()), ..Playlist::default() });
    assert_eq!(delete_from_library_request(&own).unwrap().path, "/v1/me/library/playlists/p.Synth");
    assert!(delete_from_library_request(&cat_song).is_err(), "not in the library");
    assert!(delete_from_library_request(&Item::Song(song(None, Some("i.a/b")))).is_err());
    assert!(delete_from_library_request(&Item::Artist(Artist { library_id: Some("r.1".into()), ..Artist::default() })).is_err());
}

#[test]
fn playlist_requests_append_or_create() {
    let songs = [
        song(Some("1000000001"), Some("i.SynthA")),
        song(Some("1000000002"), None),
        song(None, Some("i.SynthUpload")),
        song(None, None),
        song(Some("bad/id"), None),
    ];
    assert_eq!(
        add_to_playlist_request("p.SynthList", &songs).unwrap(),
        Request {
            method: Method::Post,
            path: "/v1/me/library/playlists/p.SynthList/tracks".into(),
            query: vec![],
            body: Some(json!({"data": [
                {"id": "i.SynthA", "type": "library-songs"},
                {"id": "1000000002", "type": "songs"},
                {"id": "i.SynthUpload", "type": "library-songs"}
            ]})),
        }
    );
    assert!(add_to_playlist_request("pl.synth01", &songs).is_err(), "a catalogue playlist cannot be edited");
    assert!(add_to_playlist_request("p.SynthList", &[]).is_err());
    assert!(add_to_playlist_request("p.SynthList", &[song(None, None)]).is_err());
    assert!(add_to_playlist_request("../p", &songs).is_err());

    assert_eq!(
        create_playlist_request("  Road Trip  ", " For the drive ", &songs[1..2]).unwrap(),
        Request {
            method: Method::Post,
            path: "/v1/me/library/playlists".into(),
            query: vec![],
            body: Some(json!({
                "attributes": {"name": "Road Trip", "description": "For the drive"},
                "relationships": {"tracks": {"data": [{"id": "1000000002", "type": "songs"}]}}
            })),
        }
    );
    // No description, no songs: neither is sent.
    assert_eq!(create_playlist_request("Empty", "  ", &[]).unwrap().body, Some(json!({"attributes": {"name": "Empty"}})));
    assert!(create_playlist_request("   ", "x", &songs).is_err());
    // A name with quotes and a newline stays a JSON string.
    let odd = create_playlist_request("A \"quoted\"\nname", "", &[]).unwrap();
    assert_eq!(odd.body.unwrap()["attributes"]["name"], "A \"quoted\"\nname");
}

#[test]
fn station_tracks_request_and_write_answers() {
    assert_eq!(
        next_tracks_request("ra.u-synthpersonal", 10).unwrap(),
        Request {
            method: Method::Post,
            path: "/v1/me/stations/next-tracks/ra.u-synthpersonal".into(),
            query: vec![("limit".into(), "10".into())],
            body: None,
        }
    );
    assert_eq!(next_tracks_request("ra.1", 0).unwrap().query[0].1, "1");
    assert!(next_tracks_request("ra/../x", 10).is_err());

    let put = rate_request(&Item::Song(song(Some("1"), None)), Rating::Love).unwrap();
    let clear = rate_request(&Item::Song(song(Some("1"), None)), Rating::None).unwrap();
    let delete = delete_from_library_request(&Item::Song(song(None, Some("i.S")))).unwrap();
    for ok in [200, 201, 202, 204] {
        assert!(check_write(&put, ok, "").is_ok(), "{ok}");
    }
    assert!(check_write(&clear, 404, "").is_ok(), "clearing a rating that is not there is done");
    assert!(check_write(&delete, 404, "").is_err(), "deleting what is not there is not");
    let refused = check_write(&put, 401, "").unwrap_err().to_string();
    assert!(refused.contains("sign in"), "{refused}");
    let failed = check_write(&put, 500, &"x".repeat(10_000)).unwrap_err().to_string();
    assert!(failed.contains("PUT /v1/me/ratings/songs/1") && failed.len() < 300, "{failed}");
    assert!(check_write(&put, 400, "{}").is_err());
}

#[test]
fn get_requests_and_url_safe_query_values() {
    let r = Request::get("/v1/catalog/us/stations", &[("filter[featured]", "apple-music-live-radio")]);
    assert_eq!((r.method, r.path.as_str(), r.body), (Method::Get, "/v1/catalog/us/stations", None));
    assert_eq!(r.query, [("filter[featured]".to_string(), "apple-music-live-radio".to_string())]);
    for ok in ["filter[featured]", "ids[songs]", "songs,albums,playlists", "pl.u-abc_1~", "1000000001", "a:b"] {
        assert!(url_safe(ok), "{ok}");
    }
    for encoded in ["", "a b", "a+b", "a&b=c", "100%", "x#y", "caf\u{e9}", "a/b", "a?b"] {
        assert!(!url_safe(encoded), "{encoded}");
    }
}

// ---- the network glue, on a made-up Apple Music -------------------------------------------------
//
// `Client::faked` answers every request in place of Apple, so these check what each `Client`
// method asks for and how it puts the answers together (concurrent answers, partial failures,
// paging limits, follow-up requests). Nothing is sent anywhere; the answers are the synthetic
// fixtures above.

mod glue {
    use super::*;
    use crate::Client;
    use std::sync::{Arc, Mutex};

    /// Every request a fake client was asked, as "METHOD /path?k=v&k=v".
    type Log = Arc<Mutex<Vec<String>>>;

    /// A client whose every request `route` answers with a status and a body.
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
        log.lock().unwrap().clone()
    }

    fn ok(body: &str) -> (u16, String) {
        (200, body.to_string())
    }

    fn missing() -> (u16, String) {
        (404, String::new())
    }

    /// A failure that is not retried (a 4xx), so no test waits.
    fn refused() -> (u16, String) {
        (400, r#"{"errors":[{"status":"400"}]}"#.to_string())
    }

    fn unexpected(path: &str) -> (u16, String) {
        (418, format!("unexpected request for {path}"))
    }

    fn param(query: &[(&str, &str)], key: &str) -> Option<String> {
        query.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
    }

    fn names(playlists: &[Playlist]) -> Vec<&str> {
        playlists.iter().map(|p| p.name.as_str()).collect()
    }

    // ---- Home ----

    const RECENT: &str = r#"{"data":[{"id":"1000000901","type":"albums","attributes":{"name":"Recent Album","artistName":"Test Artist"}}]}"#;
    const HEAVY: &str = r#"{"data":[{"id":"pl.synth0901","type":"playlists","attributes":{"name":"Heavy List"}}]}"#;

    fn home_route(
        recs: (u16, String),
        recent: (u16, String),
        heavy: (u16, String),
    ) -> impl Fn(&str, &str, &[(&str, &str)]) -> (u16, String) + Send + Sync + 'static {
        move |_: &str, path: &str, _: &[(&str, &str)]| match path {
            "/v1/me/recommendations" => recs.clone(),
            "/v1/me/recent/played" => recent.clone(),
            "/v1/me/history/heavy-rotation" => heavy.clone(),
            _ => unexpected(path),
        }
    }

    #[test]
    fn home_merges_its_three_answers_and_shows_whatever_loaded() {
        let (c, log) = client(home_route(ok(HOME), ok(RECENT), ok(HEAVY)));
        let page = c.home_page().unwrap();
        assert_eq!(
            titles(&page.shelves),
            ["Playlists Made for You", "Recently Played", "Heavy Rotation", "Stations for You", "More Like Made Up Album", "Chill", "Moods", "Odd Items"]
        );
        assert_eq!(tags(&page.shelves[1]), ["album:1000000001", "station:ra.u-synthpersonal", "album:1000000002"], "Home's own Recently Played");
        assert_eq!(tags(&page.shelves[2]), ["playlist:pl.synth0901"]);
        let mut asked = logged(&log);
        asked.sort();
        assert_eq!(asked, ["GET /v1/me/history/heavy-rotation?limit=10", "GET /v1/me/recent/played?limit=10", "GET /v1/me/recommendations?"]);

        // The recommendations failed: the two lists make the page.
        let (c, _) = client(home_route(refused(), ok(RECENT), ok(HEAVY)));
        let page = c.home_page().unwrap();
        assert_eq!(titles(&page.shelves), ["Recently Played", "Heavy Rotation"]);
        assert_eq!(tags(&page.shelves[0]), ["album:1000000901"]);
        // A list failed: the rest shows without it.
        let (c, _) = client(home_route(ok(HOME), ok(RECENT), refused()));
        let page = c.home_page().unwrap();
        assert_eq!(page.shelves.len(), 7);
        assert!(!titles(&page.shelves).contains(&"Heavy Rotation"));
        // Everything failed: the first failure (the recommendations') is the answer.
        let (c, _) = client(home_route(refused(), refused(), refused()));
        let e = format!("{:#}", c.home_page().unwrap_err());
        assert!(e.contains("/v1/me/recommendations") && e.contains("HTTP 400"), "{e}");
        // Nothing there at all (404s): an empty Home, not an error.
        let (c, _) = client(home_route(missing(), missing(), missing()));
        assert!(c.home_page().unwrap().shelves.is_empty());
    }

    // ---- Radio ----

    const PERSONAL: &str = r#"{"data":[{"id":"ra.u-synthpersonal","type":"stations","attributes":{"name":"Test Station","playParams":{"format":"tracks"}}}]}"#;
    const LIVE: &str = r#"{"data":[{"id":"ra.9000000002","type":"stations","attributes":{"name":"Test One Radio","isLive":true,"playParams":{"format":"stream"}}}]}"#;
    const LIVE_ASK: &str = "GET /v1/catalog/us/stations?filter[featured]=apple-music-live-radio";

    fn radio_route(editorial: (u16, String)) -> impl Fn(&str, &str, &[(&str, &str)]) -> (u16, String) + Send + Sync + 'static {
        move |_: &str, path: &str, query: &[(&str, &str)]| match path {
            "/v1/editorial/us/groupings" if param(query, "name").as_deref() == Some("radio") => editorial.clone(),
            "/v1/me/recommendations" => ok(HOME),
            "/v1/catalog/us/stations" if param(query, "filter[identity]").as_deref() == Some("personal") => ok(PERSONAL),
            "/v1/catalog/us/stations" if param(query, "filter[featured]").as_deref() == Some("apple-music-live-radio") => ok(LIVE),
            _ => unexpected(path),
        }
    }

    #[test]
    fn radio_asks_for_the_live_stations_only_when_the_editorial_page_has_none() {
        let (c, log) = client(radio_route(ok(RADIO)));
        let page = c.radio_page().unwrap();
        assert_eq!(titles(&page.shelves), ["Live Radio", "Stations for You", "On Air Now", "Latest Radio Episodes", "Stations by Genre"]);
        assert_eq!(tags(&page.shelves[1]), ["station:ra.u-synthpersonal", "station:ra.1000000010"], "personal first, no repeats");
        let mut asked = logged(&log);
        asked.sort();
        assert_eq!(
            asked,
            ["GET /v1/catalog/us/stations?filter[identity]=personal", "GET /v1/editorial/us/groupings?platform=web&name=radio", "GET /v1/me/recommendations?"],
            "the editorial page had live stations: they are not asked for again"
        );

        // No editorial page, or a failed one: the live stations are asked for last, and lead.
        for editorial in [missing(), refused()] {
            let (c, log) = client(radio_route(editorial));
            let page = c.radio_page().unwrap();
            assert_eq!(titles(&page.shelves), ["Live Radio", "Stations for You"]);
            assert_eq!(tags(&page.shelves[0]), ["station:ra.9000000002"]);
            assert_eq!(logged(&log).last().map(String::as_str), Some(LIVE_ASK));
        }
        // Everything failed: an error, not an empty page.
        let (c, _) = client(|_: &str, _: &str, _: &[(&str, &str)]| refused());
        assert!(format!("{:#}", c.radio_page().unwrap_err()).contains("HTTP 400"));
    }

    // ---- Recently Added ----

    /// A Recently Added answer: library albums `from..from + n`, and a `next` link to `next`.
    fn added(from: usize, n: usize, next: Option<usize>) -> String {
        let items: Vec<String> =
            (from..from + n).map(|i| format!(r#"{{"id":"l.Synth{i}","type":"library-albums","attributes":{{"name":"Added {i}"}}}}"#)).collect();
        let next = next.map(|o| format!(r#""next":"/v1/me/library/recently-added?offset={o}","#)).unwrap_or_default();
        format!(r#"{{{next}"data":[{}]}}"#, items.join(","))
    }

    fn offset(query: &[(&str, &str)]) -> usize {
        param(query, "offset").and_then(|o| o.parse().ok()).unwrap_or(0)
    }

    #[test]
    fn recently_added_pages_through_to_the_limit_and_stops_on_a_hostile_next_chain() {
        // Pages of 25 with a next link: 30 wanted, so the second page is asked for 5.
        let (c, log) = client(|_: &str, _: &str, query: &[(&str, &str)]| {
            let at = offset(query);
            ok(&added(at, 25, Some(at + 25)))
        });
        let items = c.library_recently_added(30).unwrap();
        assert_eq!(items.len(), 30);
        assert_eq!(tag(&items[0]), "album:l.Synth0");
        assert_eq!(tag(&items[29]), "album:l.Synth29");
        assert_eq!(
            logged(&log),
            ["GET /v1/me/library/recently-added?limit=25&relate=catalog", "GET /v1/me/library/recently-added?limit=5&relate=catalog&offset=25"]
        );

        // Pages with nothing showable (music videos) whose next links go on for ever: a bounded
        // number of requests, then what was found (nothing).
        let (c, log) = client(|_: &str, _: &str, query: &[(&str, &str)]| {
            let next = offset(query) + 25;
            ok(&format!(r#"{{"next":"/v1/me/library/recently-added?offset={next}","data":[{{"id":"x","type":"library-music-videos"}}]}}"#))
        });
        assert!(c.library_recently_added(30).unwrap().is_empty());
        assert_eq!(logged(&log).len(), 30usize.div_ceil(25) * 2 + 2);

        // A next link that does not move forward ends it; so does an empty page.
        let (c, log) = client(|_: &str, _: &str, query: &[(&str, &str)]| ok(&added(offset(query), 2, Some(25))));
        assert_eq!(c.library_recently_added(100).unwrap().len(), 4);
        assert_eq!(logged(&log).len(), 2, "offset 25 pointed at itself");
        let (c, log) = client(|_: &str, _: &str, query: &[(&str, &str)]| {
            if offset(query) == 0 {
                ok(&added(0, 2, Some(2)))
            } else {
                ok(r#"{"data":[]}"#)
            }
        });
        assert_eq!(c.library_recently_added(100).unwrap().len(), 2);
        assert_eq!(logged(&log).len(), 2);
        // Nothing there (404) is an empty list; a failure is an error.
        let (c, _) = client(|_: &str, _: &str, _: &[(&str, &str)]| missing());
        assert!(c.library_recently_added(100).unwrap().is_empty());
        let (c, _) = client(|_: &str, _: &str, _: &[(&str, &str)]| refused());
        assert!(c.library_recently_added(100).is_err());
    }

    // ---- Made for You ----

    const LIBRARY_MIXES: &str = r#"{"data":[{"id":"p.SynthMfy","type":"library-playlists","attributes":{"name":"Library Mix"}}]}"#;

    fn mfy_route(library: (u16, String), recs: (u16, String)) -> impl Fn(&str, &str, &[(&str, &str)]) -> (u16, String) + Send + Sync + 'static {
        move |_: &str, path: &str, query: &[(&str, &str)]| match path {
            "/v1/me/library/playlists" if param(query, "filter[featured]").as_deref() == Some("made-for-you") => library.clone(),
            "/v1/me/recommendations" => recs.clone(),
            _ => unexpected(path),
        }
    }

    #[test]
    fn made_for_you_shows_either_half_when_the_other_fails_and_fails_only_when_both_do() {
        let (c, log) = client(mfy_route(ok(LIBRARY_MIXES), ok(HOME)));
        assert_eq!(names(&c.made_for_you().unwrap()), ["Library Mix", "Synthetic Mix", "Second Mix"]);
        let mut asked = logged(&log);
        asked.sort();
        assert_eq!(asked, ["GET /v1/me/library/playlists?filter[featured]=made-for-you&limit=100", "GET /v1/me/recommendations?"]);

        let (c, _) = client(mfy_route(refused(), ok(HOME)));
        assert_eq!(names(&c.made_for_you().unwrap()), ["Synthetic Mix", "Second Mix"]);
        let (c, _) = client(mfy_route(ok(LIBRARY_MIXES), refused()));
        assert_eq!(names(&c.made_for_you().unwrap()), ["Library Mix"]);
        let (c, _) = client(mfy_route(missing(), missing()));
        assert!(c.made_for_you().unwrap().is_empty());
        let (c, _) = client(mfy_route(refused(), refused()));
        let e = format!("{:#}", c.made_for_you().unwrap_err());
        assert!(e.contains("/v1/me/library/playlists"), "the library's failure: {e}");
    }

    // ---- album pages ----

    const ALBUM_TRACKS: &str = r#"{"data":[
        {"id":"1000000401","type":"songs","attributes":{"name":"Opener","playParams":{"id":"1000000401","kind":"song"}}},
        {"id":"1000000402","type":"songs","attributes":{"name":"Not Here"}},
        {"id":"1000000405","type":"songs","attributes":{"name":"Closer","playParams":{"id":"1000000405","kind":"song"}}}]}"#;

    fn album_route(tracks: (u16, String)) -> impl Fn(&str, &str, &[(&str, &str)]) -> (u16, String) + Send + Sync + 'static {
        move |_: &str, path: &str, _: &[(&str, &str)]| match path {
            "/v1/catalog/us/albums/1000000400" => ok(ALBUM),
            "/v1/catalog/us/albums/1000000400/tracks" => tracks.clone(),
            _ => unexpected(path),
        }
    }

    #[test]
    fn a_long_album_reads_its_whole_track_list_and_keeps_what_came_when_that_fails() {
        let (c, log) = client(album_route(ok(ALBUM_TRACKS)));
        let (album, songs, extras) = c.album_page("1000000400").unwrap();
        assert_eq!(album.name, "Test Album Six");
        assert_eq!(songs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Opener", "Not Here", "Closer"]);
        assert_eq!(titles(&extras.shelves), ["Other Versions", "More by Test Artist Six", "Featured On"]);
        assert_eq!(
            logged(&log),
            [
                "GET /v1/catalog/us/albums/1000000400?views=other-versions,more-by-artist,appears-on,you-might-also-like&extend=editorialNotes",
                "GET /v1/catalog/us/albums/1000000400/tracks?limit=100",
            ]
        );
        // The full list failed, or came back shorter: the tracks that came with the album stay.
        for tracks in [refused(), ok(r#"{"data":[{"id":"1000000401","type":"songs","attributes":{"name":"Opener"}}]}"#)] {
            let (c, _) = client(album_route(tracks));
            let (_, songs, _) = c.album_page("1000000400").unwrap();
            assert_eq!(songs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Opener", "Not Here"]);
        }
        // A short album: one request.
        let short = ALBUM.replace(r#""next":"/v1/catalog/us/albums/1000000400/tracks?offset=300","#, "");
        let (c, log) = client(move |_: &str, _: &str, _: &[(&str, &str)]| ok(&short));
        assert_eq!(c.album_page("1000000400").unwrap().1.len(), 2);
        assert_eq!(logged(&log).len(), 1);
        // No such album: an error that says so; a bad id is never sent.
        let (c, log) = client(|_: &str, _: &str, _: &[(&str, &str)]| missing());
        assert!(c.album_page("1000000400").is_err());
        assert!(c.album_page("../me").is_err());
        assert_eq!(logged(&log).len(), 1);
    }

    // ---- stations ----

    fn station_route(album_artists: (u16, String)) -> impl Fn(&str, &str, &[(&str, &str)]) -> (u16, String) + Send + Sync + 'static {
        move |_: &str, path: &str, _: &[(&str, &str)]| match path {
            "/v1/catalog/us/albums/1000000400/artists" => album_artists.clone(),
            "/v1/catalog/us/artists/1000000602/station" => {
                ok(r#"{"data":[{"id":"ra.1000000602","type":"stations","attributes":{"name":"Test Artist Station","playParams":{"format":"tracks"}}}]}"#)
            }
            "/v1/me/library/songs/i.Synth1/catalog" => ok(r#"{"data":[{"id":"1000000610","type":"songs"}]}"#),
            "/v1/catalog/us/songs/1000000610/station" => ok(r#"{"data":[{"id":"ra.1000000610","type":"stations","attributes":{"name":"Test Song Station"}}]}"#),
            _ => unexpected(path),
        }
    }

    #[test]
    fn create_station_finds_an_albums_station_through_its_artist_and_a_library_songs_through_the_catalogue() {
        let album = Item::Album(Album { catalog_id: Some("1000000400".into()), ..Album::default() });
        let artists = r#"{"data":[{"id":"1000000602","type":"artists"},{"id":"1000000603","type":"artists"}]}"#;
        let (c, log) = client(station_route(ok(artists)));
        let st = c.station_for(&album).unwrap().expect("a station");
        assert_eq!((st.id.as_str(), st.name.as_str(), st.live), ("ra.1000000602", "Test Artist Station", false));
        assert_eq!(logged(&log), ["GET /v1/catalog/us/albums/1000000400/artists?", "GET /v1/catalog/us/artists/1000000602/station?"]);
        // An album without artists (or not there): no station, and no second request.
        for answer in [ok(r#"{"data":[]}"#), missing()] {
            let (c, log) = client(station_route(answer));
            assert_eq!(c.station_for(&album).unwrap(), None);
            assert_eq!(logged(&log).len(), 1);
        }
        // A library song: its catalogue id first, then that song's station.
        let (c, log) = client(station_route(missing()));
        let lib_song = Item::Song(song(None, Some("i.Synth1")));
        assert_eq!(c.station_for(&lib_song).unwrap().map(|s| s.id), Some("ra.1000000610".into()));
        assert_eq!(logged(&log), ["GET /v1/me/library/songs/i.Synth1/catalog?", "GET /v1/catalog/us/songs/1000000610/station?"]);
        // Nothing to ask: a playlist has no station, a station is its own, an album only in the
        // library has none.
        let (c, log) = client(station_route(missing()));
        assert_eq!(c.station_for(&Item::Playlist(Playlist { catalog_id: Some("pl.synth1".into()), ..Playlist::default() })).unwrap(), None);
        assert_eq!(c.station_for(&Item::Station(station("ra.1", false))).unwrap().map(|s| s.id), Some("ra.1".into()));
        assert_eq!(c.station_for(&Item::Album(Album { library_id: Some("l.Synth1".into()), ..Album::default() })).unwrap(), None);
        assert!(logged(&log).is_empty());
    }

    #[test]
    fn station_songs_are_posted_for_and_a_failed_post_is_never_sent_again() {
        let (c, log) = client(|_: &str, path: &str, _: &[(&str, &str)]| match path {
            "/v1/me/stations/next-tracks/ra.1" => ok(
                r#"{"data":[{"id":"1000001001","type":"songs","attributes":{"name":"Station Song","playParams":{"id":"1000001001","kind":"song"}}}]}"#,
            ),
            "/v1/me/stations/next-tracks/ra.gone" => missing(),
            _ => (500, "busy".into()),
        });
        assert_eq!(c.station_next_tracks("ra.1").unwrap().len(), 1);
        assert!(c.station_next_tracks("ra.gone").unwrap().is_empty());
        assert!(c.station_next_tracks("ra.busy").is_err());
        assert_eq!(
            logged(&log),
            [
                "POST /v1/me/stations/next-tracks/ra.1?limit=10",
                "POST /v1/me/stations/next-tracks/ra.gone?limit=10",
                "POST /v1/me/stations/next-tracks/ra.busy?limit=10",
            ],
            "the POST that failed was sent once"
        );
    }

    #[test]
    fn a_rating_is_put_or_deleted_once_and_a_refusal_says_so() {
        let (c, log) = client(|method: &str, _: &str, _: &[(&str, &str)]| match method {
            "PUT" => (204, String::new()),
            _ => (401, String::new()),
        });
        let it = Item::Song(song(Some("1000000500"), None));
        c.rate(&it, Rating::Love).unwrap();
        let e = format!("{:#}", c.rate(&it, Rating::None).unwrap_err());
        assert!(e.contains("refused"), "{e}");
        assert_eq!(logged(&log), ["PUT /v1/me/ratings/songs/1000000500?", "DELETE /v1/me/ratings/songs/1000000500?"]);
    }
}
