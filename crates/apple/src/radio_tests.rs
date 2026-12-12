//! Tests of radio (live stations, episodes, shows) and library pins, on synthetic fixtures shaped
//! like the live answers (every name, id and host here is made up). Nothing is sent: the network
//! glue runs against `Client::faked`, and Pin and Unpin are built and inspected.

use crate::browse::{Item, Shelf};
use crate::models::{Album, Song};
use crate::pins::{self, pin_id, MAX_PINS};
use crate::radio::{self, apple_https, assets_query, license_body, license_of, show_header, stream_of, RadioStream, BROADCASTER};
use crate::requests::Method;
use crate::shelves;
use crate::Client;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---- fixtures ----------------------------------------------------------------------------------

/// `GET /v1/catalog/{sf}/stations/{id}` for a live station.
const LIVE: &str = r#"{"data":[{"id":"ra.9100000001","type":"stations","attributes":{"name":"Test One Live",
  "isLive":true,"kind":"streaming","mediaKind":"audio","requiresSubscription":false,"stationProviderName":"Test Provider",
  "supportedDrms":["fairplay","playready","widevine"],
  "playParams":{"format":"stream","hasDrm":true,"id":"ra.9100000001","kind":"radioStation","mediaType":0,"stationHash":"Q2t+/xY="}}}]}"#;

/// The same for an episode of a radio show.
const EPISODE: &str = r#"{"data":[{"id":"ra.9100000002","type":"stations","attributes":{"name":"Episode 12",
  "isLive":false,"kind":"streaming","streamingRadioSubType":"Episode","durationInMillis":3600000,
  "airTime":{"start":"2026-03-04T19:00:00Z","end":"2026-03-04T20:00:00Z"},
  "editorialNotes":{"name":"Episode 12","short":"A made-up hour.","standard":"The Test Show"},
  "playParams":{"format":"stream","hasDrm":true,"id":"ra.9100000002","kind":"radioStation","mediaType":0,"stationHash":"AbC","streamingKind":1}}}]}"#;

/// A broadcaster (another provider's stream, no DRM).
const BROADCAST: &str = r#"{"data":[{"id":"ra.9100000003","type":"stations","attributes":{"name":"Test FM",
  "isLive":true,"kind":"streaming","streamingRadioSubType":"Shoutcast","stationProviderName":"Test Tuner",
  "playParams":{"format":"stream","hasDrm":false,"id":"ra.9100000003","kind":"radioStation","mediaType":0,"stationHash":"x","streamingKind":2}}}]}"#;

/// An algorithmic station (songs).
const ALGORITHMIC: &str = r#"{"data":[{"id":"ra.9100000004","type":"stations","attributes":{"name":"Test Mix",
  "isLive":false,"kind":"editorial","playParams":{"format":"tracks","hasDrm":false,"id":"ra.9100000004","kind":"radioStation"}}}]}"#;

/// `GET /v1/play/assets?...&keyFormat=web`.
const ASSETS: &str = r#"{"results":{"assets":[{"url":"https://test-radio.apple.com/live/test/master.m3u8",
  "keyServerUrl":"https://test-keys.apple.com/v1/radio/streaming-key-delivery",
  "fairPlayKeyCertificateUrl":"https://test-certs.apple.com/cert.bin","widevineKeyCertificateUrl":"https://test-keys.apple.com/wv"}]}}"#;

/// A broadcaster's answer: a `.pls` on another host.
const ASSETS_PLS: &str = r#"{"results":{"assets":[{"url":"https://pls.test-tuner.example/tune.pls?id=1"}]}}"#;

/// `GET /v1/catalog/{sf}/apple-curators/{id}` for a radio show.
const SHOW: &str = r#"{"data":[{"id":"9100000010","type":"apple-curators","attributes":{"name":"The Test Show",
  "kind":"Show","shortName":"Test Show","showHostName":"Tess T. Host",
  "editorialNotes":{"standard":"A made-up show &amp; its <i>notes</i>.","short":"Made up."}},
  "relationships":{"grouping":{"data":[{"id":"910011","type":"groupings","href":"/v1/editorial/xx/groupings/910011"}]},
  "playlists":{"data":[]}}}]}"#;

/// The show's editorial grouping (one tab of titled elements).
const SHOW_GROUPING: &str = r#"{"data":[{"id":"910011","type":"groupings","attributes":{"name":"The Test Show","genreNames":[]},
 "relationships":{"curator":{"data":[{"id":"9100000010","type":"apple-curators"}]},"tabs":{"data":[
  {"id":"t1","type":"editorial-elements","attributes":{"name":"Tab"},"relationships":{"children":{"data":[
   {"id":"g1","type":"editorial-elements","attributes":{"name":"Latest Episodes"},"relationships":{"contents":{"data":[
     {"id":"ra.9100000002","type":"stations","attributes":{"name":"Episode 12","isLive":false,"streamingRadioSubType":"Episode",
       "durationInMillis":3600000,"editorialNotes":{"standard":"The Test Show"},
       "playParams":{"format":"stream","kind":"radioStation","streamingKind":1}}},
     {"id":"ra.9100000005","type":"stations","attributes":{"name":"Episode 11","isLive":false,
       "airTime":{"start":"2026-02-25T19:00:00Z"},"playParams":{"format":"stream","kind":"radioStation","streamingKind":1}}}]}}},
   {"id":"g2","type":"editorial-elements","attributes":{"name":"Albums"},"relationships":{"contents":{"data":[
     {"id":"9100000020","type":"albums","attributes":{"name":"Test Album","artistName":"Test Artist"}}]}}},
   {"id":"g3","type":"editorial-elements","attributes":{"name":"You Might Also Like"},"relationships":{"contents":{"data":[
     {"id":"9100000011","type":"apple-curators","attributes":{"name":"Another Test Show","kind":"Show"}},
     {"id":"9100000012","type":"apple-curators","attributes":{"name":"Test Editors","kind":"Editorial"}}]}}},
   {"id":"g4","type":"editorial-elements","attributes":{"name":"As Heard On"},"relationships":{"contents":{"data":[
     {"id":"ra.9100000001","type":"stations","attributes":{"name":"Test One Live","isLive":true,"playParams":{"format":"stream"}}}]}}}
  ]}}}]}}}]}"#;

/// `GET /v1/me/library/pins?meta=libraryPin&...`: a pinned album, a pinned song, an unknown kind.
const PINS: &str = r#"{"data":[
  {"id":"l.TestAlbum1","type":"library-albums","attributes":{"name":"Pinned Album","artistName":"Test Band","trackCount":9,
    "playParams":{"id":"l.TestAlbum1","kind":"album","isLibrary":true}},"meta":{"libraryPin":{"action":"play","positionUUID":"00000000-0000-0000-0000-000000000001"}}},
  {"id":"i.TestSong1","type":"library-songs","attributes":{"name":"Pinned Song","artistName":"Test Band","albumName":"Pinned Album",
    "durationInMillis":180000,"playParams":{"id":"i.TestSong1","kind":"song","isLibrary":true,"catalogId":"9100000030"}},
    "meta":{"libraryPin":{"action":"drillIn","positionUUID":"00000000-0000-0000-0000-000000000002"}}},
  {"id":"mv.1","type":"library-music-videos","attributes":{"name":"A Video"}}]}"#;

fn stream(live: bool) -> RadioStream {
    RadioStream {
        station_id: "ra.9100000001".into(),
        url: "https://test-radio.apple.com/live/test/master.m3u8".into(),
        key_server: "https://test-keys.apple.com/v1/radio/streaming-key-delivery".into(),
        live,
    }
}

fn titles(shelves: &[Shelf]) -> Vec<&str> {
    shelves.iter().map(|s| s.title.as_str()).collect()
}

fn as_show(item: &Item) -> &crate::browse::Show {
    match item {
        Item::Show(s) => s,
        other => panic!("not a show: {other:?}"),
    }
}

/// What a fake Apple Music was asked: method, path, query, body.
type Seen = Arc<Mutex<Vec<(String, String, Vec<(String, String)>, Option<Value>)>>>;

/// A fake Apple Music that answers `answer(method, path)` and records every request.
fn faked(answer: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> (Client, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let client = Client::faked("xx", move |method, path, query, body| {
        let q = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        log.lock().unwrap().push((method.to_string(), path.to_string(), q, body.cloned()));
        Ok(answer(method, path))
    });
    (client, seen)
}

// ---- playing: the stream -----------------------------------------------------------------------

#[test]
fn a_live_station_asks_for_its_assets_with_its_play_parameters() {
    let (query, live) = assets_query(LIVE).unwrap();
    assert!(live);
    let get = |k: &str| query.iter().find(|(q, _)| q == k).map(|(_, v)| v.as_str());
    assert_eq!(get("id"), Some("ra.9100000001"));
    assert_eq!(get("kind"), Some("radioStation"));
    assert_eq!(get("format"), Some("stream"));
    assert_eq!(get("hasDrm"), Some("true"));
    assert_eq!(get("mediaType"), Some("0"));
    assert_eq!(get("stationHash"), Some("Q2t+/xY="), "sent as it is (the client encodes it)");
    assert_eq!(query.last().map(|(k, v)| (k.as_str(), v.as_str())), Some(("keyFormat", "web")));

    let (query, live) = assets_query(EPISODE).unwrap();
    assert!(!live, "an episode is not live");
    assert!(query.contains(&("streamingKind".into(), "1".into())));
}

#[test]
fn broadcasters_and_algorithmic_stations_are_not_radio_streams() {
    assert_eq!(assets_query(BROADCAST).unwrap_err().to_string(), BROADCASTER);
    assert!(assets_query(ALGORITHMIC).unwrap_err().to_string().contains("plays songs"));
    assert!(assets_query("not json").is_err());
    assert!(assets_query(r#"{"data":[]}"#).is_err());
    assert!(assets_query(r#"{"data":[{"attributes":{"name":"x"}}]}"#).is_err());
}

#[test]
fn the_stream_and_its_key_server_are_apples_https_urls() {
    let s = stream_of("ra.9100000001", true, ASSETS).unwrap();
    assert_eq!(s, stream(true));
    assert_eq!(stream_of("ra.9100000003", true, ASSETS_PLS).unwrap_err().to_string(), BROADCASTER);
    // The user's token goes to the key server: only Apple's hosts, over https.
    let evil = ASSETS.replace("https://test-keys.apple.com/", "https://test-keys.apple.com.evil.example/");
    assert!(stream_of("ra.1", true, &evil).is_err());
    let plain = ASSETS.replace("https://test-radio.apple.com", "http://test-radio.apple.com");
    assert!(stream_of("ra.1", true, &plain).is_err());
    let no_key = r#"{"results":{"assets":[{"url":"https://test-radio.apple.com/x.m3u8"}]}}"#;
    assert!(stream_of("ra.1", true, no_key).unwrap_err().to_string().contains("key server"));
    assert!(stream_of("ra.1", true, r#"{"results":{"assets":[]}}"#).is_err());

    for ok in ["https://apple.com/x", "https://a.b.apple.com/x?y=1", "https://LINEAR.TV.APPLE.COM/v1"] {
        assert!(apple_https(ok).is_ok(), "{ok}");
    }
    for bad in ["http://apple.com/x", "https://apple.com.example/x", "https://notapple.com/x", "https://user@apple.com/x", "https://apple.com:8443/x", "https:///x", "ftp://apple.com/"] {
        assert!(apple_https(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_license_request_is_the_web_players_for_live_and_for_episodes() {
    let key = "data:text/plain;mt=UNKNOWN;charset=UTF-16;base64,AAAA";
    let body = license_body(&stream(true), key, "Q0hBTExFTkdF");
    assert_eq!(body, json!({"challenge":"Q0hBTExFTkdF","uri":key,"key-system":"com.microsoft.playready","event":"beats1"}));
    let body = license_body(&stream(false), key, "Q0g=");
    assert_eq!(
        body,
        json!({"challenge":"Q0g=","uri":key,"key-system":"com.microsoft.playready","adamId":"ra.9100000001","isLibrary":false,"user-initiated":true})
    );
}

#[test]
fn the_license_answer_is_read_flat_or_nested_and_refusals_read_plainly() {
    assert_eq!(license_of(200, r#"{"status":0,"license":"AQID"}"#).unwrap(), vec![1, 2, 3]);
    assert_eq!(license_of(200, r#"{"streaming-response":{"streaming-keys":[{"status":0,"license":"BAU="}]}}"#).unwrap(), vec![4, 5]);
    assert_eq!(license_of(200, r#"{"license-responses":[{"status":0,"license":"Bg=="}]}"#).unwrap(), vec![6]);
    assert!(license_of(200, r#"{"status":-1004}"#).unwrap_err().to_string().contains("too many devices"));
    assert!(license_of(200, r#"{"errorCode":-1017}"#).unwrap_err().to_string().contains("not available in your country"));
    assert!(license_of(200, r#"{"status":-1021,"license":"AQID"}"#).unwrap_err().to_string().contains("-1021"));
    assert!(license_of(500, r#"{"message":"busy"}"#).unwrap_err().to_string().contains("HTTP 500"));
    assert!(license_of(200, r#"{"status":0}"#).unwrap_err().to_string().contains("no license"));
    assert!(license_of(200, r#"{"status":0,"license":"%%%"}"#).is_err());
    assert!(license_of(502, "<html>").is_err());
}

#[test]
fn the_network_glue_asks_for_the_station_then_its_assets_and_posts_the_license_to_the_key_server() {
    let (client, seen) = faked(|method, path| match (method, path) {
        ("GET", "/v1/catalog/xx/stations/ra.9100000001") => (200, LIVE.into()),
        ("GET", "/v1/play/assets") => (200, ASSETS.into()),
        ("POST", "https://test-keys.apple.com/v1/radio/streaming-key-delivery") => (200, r#"{"status":0,"license":"AQID"}"#.into()),
        _ => (404, String::new()),
    });
    let s = client.radio_stream("ra.9100000001").unwrap();
    assert!(s.live);
    let lic = client.radio_license(&s, "data:;base64,AA==", "Q0g=").unwrap();
    assert_eq!(lic, vec![1, 2, 3]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().map(|(m, p, _, _)| format!("{m} {p}")).collect::<Vec<_>>(), [
        "GET /v1/catalog/xx/stations/ra.9100000001",
        "GET /v1/play/assets",
        "POST https://test-keys.apple.com/v1/radio/streaming-key-delivery",
    ]);
    assert!(seen[1].2.contains(&("keyFormat".into(), "web".into())));
    assert!(seen[1].2.contains(&("stationHash".into(), "Q2t+/xY=".into())));
    assert_eq!(seen[2].3.as_ref().and_then(|b| b.get("event")).and_then(Value::as_str), Some("beats1"));

    // A key server elsewhere is never posted to, whatever the stream says.
    let (client, seen) = faked(|_, _| (200, r#"{"status":0,"license":"AQID"}"#.into()));
    let mut wrong = stream(true);
    wrong.key_server = "https://keys.example/v1".into();
    assert!(client.radio_license(&wrong, "k", "c").is_err());
    assert!(seen.lock().unwrap().is_empty(), "nothing sent");
    assert!(client.radio_stream("../x").is_err(), "a malformed id goes nowhere");
}

// ---- shows and episodes ------------------------------------------------------------------------

#[test]
fn a_show_and_its_episodes_are_show_items() {
    let shelves = shelves::editorial_shelves(SHOW_GROUPING).unwrap();
    assert_eq!(titles(&shelves), ["Latest Episodes", "Albums", "You Might Also Like", "As Heard On"]);
    let ep = as_show(&shelves[0].items[0]);
    assert_eq!((ep.id.as_str(), ep.name.as_str(), ep.subtitle.as_str()), ("ra.9100000002", "Episode 12", "The Test Show"));
    assert!(ep.episode);
    assert_eq!(ep.duration_ms, Some(3_600_000));
    // No notes: the day it aired.
    let older = as_show(&shelves[0].items[1]);
    assert_eq!((older.subtitle.as_str(), older.duration_ms), ("25 Feb 2026", None));
    // A show is a show; an editors' curator is not shown at all.
    assert_eq!(shelves[2].items.len(), 1);
    let other = as_show(&shelves[2].items[0]);
    assert_eq!((other.id.as_str(), other.name.as_str(), other.episode), ("9100000011", "Another Test Show", false));
    // A live station stays a station.
    assert!(matches!(&shelves[3].items[0], Item::Station(s) if s.live));
}

#[test]
fn the_show_item_carries_its_host_and_odd_shapes_are_skipped() {
    let v: Value = serde_json::from_str(SHOW).unwrap();
    let s = radio::show(&v["data"][0]).unwrap();
    assert_eq!((s.id.as_str(), s.name.as_str(), s.subtitle.as_str(), s.episode), ("9100000010", "The Test Show", "Tess T. Host", false));
    assert!(radio::show(&json!({"type":"apple-curators","id":"1","attributes":{"name":"x"}})).is_none(), "no kind: not a show");
    assert!(radio::show(&json!({"type":"apple-curators","id":"../1","attributes":{"kind":"Show"}})).is_none(), "a malformed id");
    assert!(radio::show(&json!({"type":"stations","id":"1","attributes":{"kind":"Show"}})).is_none());
    // A live station flagged as an episode is still live, not an episode.
    let on_air = json!({"type":"stations","id":"ra.1","attributes":{"isLive":true,"streamingRadioSubType":"Episode"}});
    assert!(radio::episode(&on_air).is_none());
    let v: Value = serde_json::from_str(LIVE).unwrap();
    assert!(radio::episode(&v["data"][0]).is_none());
    let v: Value = serde_json::from_str(EPISODE).unwrap();
    assert_eq!(radio::episode(&v["data"][0]).unwrap().subtitle, "The Test Show");
    assert!(radio::is_radio_id("ra.9100000002") && !radio::is_radio_id("9100000030"));
}

#[test]
fn a_shows_page_is_its_name_host_notes_and_grouping() {
    let (page, grouping) = show_header(SHOW).unwrap();
    assert_eq!((page.title.as_str(), page.subtitle.as_str()), ("The Test Show", "Hosted by Tess T. Host"));
    assert_eq!(page.notes, "A made-up show & its notes.");
    assert_eq!(grouping.as_deref(), Some("910011"));
    let editors = SHOW.replace(r#""kind":"Show""#, r#""kind":"Editorial""#);
    assert!(show_header(&editors).is_err());
    assert!(show_header(r#"{"data":[]}"#).is_err());
    let (_, none) = show_header(r#"{"data":[{"id":"1","type":"apple-curators","attributes":{"name":"Bare","kind":"Show"}}]}"#).unwrap();
    assert_eq!(none, None);

    let (client, seen) = faked(|_, path| match path {
        "/v1/catalog/xx/apple-curators/9100000010" => (200, SHOW.into()),
        "/v1/editorial/xx/groupings/910011" => (200, SHOW_GROUPING.into()),
        _ => (404, String::new()),
    });
    let page = client.show_page("9100000010").unwrap();
    assert_eq!(page.title, "The Test Show");
    assert_eq!(titles(&page.shelves), ["Latest Episodes", "Albums", "You Might Also Like", "As Heard On"]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen[1].2, [("platform".to_string(), "web".to_string())]);
    assert!(Client::faked("xx", |_, _, _, _| Ok((404, String::new()))).show_page("9100000010").is_err());
}

#[test]
fn an_artists_radio_shows_view_maps_to_shows() {
    let body = r#"{"data":[{"id":"9100000040","type":"artists","attributes":{"name":"Test Artist"},
      "views":{"radio-shows":{"attributes":{"title":"Radio Shows"},"data":[
        {"id":"9100000010","type":"apple-curators","attributes":{"name":"The Test Show","kind":"Show","showHostName":"Tess T. Host"}}]}}}]}"#;
    let page = shelves::artist_page(body).unwrap();
    assert_eq!(titles(&page.shelves), ["Radio Shows"]);
    assert_eq!(as_show(&page.shelves[0].items[0]).subtitle, "Tess T. Host");
}

#[test]
fn budget_a_long_show_page_maps_quickly() {
    // Largest plausible input: a long-running show's grouping, 60 shelves of 100 episodes.
    let episodes: Vec<String> = (0..100)
        .map(|i| format!(r#"{{"id":"ra.9{i:09}","type":"stations","attributes":{{"name":"Episode {i}","isLive":false,"streamingRadioSubType":"Episode","durationInMillis":3600000,"editorialNotes":{{"standard":"The Test Show"}},"playParams":{{"format":"stream","streamingKind":1}}}}}}"#))
        .collect();
    let shelf = |n: usize| format!(r#"{{"id":"g{n}","type":"editorial-elements","attributes":{{"name":"Episodes {n}"}},"relationships":{{"contents":{{"data":[{}]}}}}}}"#, episodes.join(","));
    let body = format!(
        r#"{{"data":[{{"id":"1","type":"groupings","relationships":{{"tabs":{{"data":[{{"id":"t","type":"editorial-elements","relationships":{{"children":{{"data":[{}]}}}}}}]}}}}}}]}}"#,
        (0..60).map(shelf).collect::<Vec<_>>().join(",")
    );
    let t = Instant::now();
    let shelves = shelves::editorial_shelves(&body).unwrap();
    let took = t.elapsed();
    assert_eq!(shelves.len(), 60);
    assert!(shelves.iter().all(|s| s.items.len() == 100 && s.items.iter().all(|i| matches!(i, Item::Show(s) if s.episode))));
    assert!(took < Duration::from_millis(500), "6,000 episodes took {took:?}");
}

// ---- pins --------------------------------------------------------------------------------------

#[test]
fn pins_are_read_as_the_web_app_reads_them() {
    let req = pins::pins_request();
    assert_eq!((req.method, req.path.as_str()), (Method::Get, "/v1/me/library/pins"));
    assert!(req.query.contains(&("meta".into(), "libraryPin".into())));
    assert!(req.query.contains(&("limit".into(), MAX_PINS.to_string())));
    let items = pins::pins(PINS).unwrap();
    assert_eq!(items.len(), 2, "the video is skipped");
    assert!(matches!(&items[0], Item::Album(a) if a.library_id.as_deref() == Some("l.TestAlbum1") && a.name == "Pinned Album"));
    assert!(matches!(&items[1], Item::Song(s) if s.library_id.as_deref() == Some("i.TestSong1")));
    assert!(pins::pins(r#"{"data":[]}"#).unwrap().is_empty());
    assert!(pins::pins("nope").is_err());
}

#[test]
fn pin_and_unpin_are_requests_on_the_library_id_and_never_on_anything_else() {
    let album = Item::Album(Album { library_id: Some("l.TestAlbum1".into()), catalog_id: Some("9100000020".into()), ..Album::default() });
    let pin = pins::pin_request(&album).unwrap();
    assert_eq!((pin.method, pin.path.as_str(), pin.body.as_ref(), pin.query.len()), (Method::Post, "/v1/me/library/pins/l.TestAlbum1", None, 0));
    let unpin = pins::unpin_request(&album).unwrap();
    assert_eq!((unpin.method, unpin.path.as_str()), (Method::Delete, "/v1/me/library/pins/l.TestAlbum1"));
    // Only library items: a catalogue song, a station, a show, a malformed id.
    let catalog_song = Item::Song(Song { catalog_id: Some("9100000030".into()), ..Song::default() });
    assert!(pins::pin_request(&catalog_song).unwrap_err().to_string().contains("in your library"));
    assert!(pins::pin_request(&Item::Station(Default::default())).unwrap_err().to_string().contains("can be pinned"));
    assert!(pins::unpin_request(&Item::Show(Default::default())).is_err());
    let bad = Item::Song(Song { library_id: Some("i.x/../y".into()), ..Song::default() });
    assert!(pin_id(&bad).is_none() && pins::pin_request(&bad).is_err());

    assert!(pins::check_pin(&pin, 204, "").is_ok());
    assert!(pins::check_pin(&unpin, 404, "").is_ok(), "unpinning what is not pinned is done");
    assert!(pins::check_pin(&pin, 400, "{}").unwrap_err().to_string().contains("at most 6 pins"));
    assert!(pins::check_pin(&pin, 403, "").unwrap_err().to_string().contains("refused"));
    assert!(pins::check_pin(&pin, 500, "busy").is_err());
}

#[test]
fn the_pin_glue_sends_what_was_built_to_a_fake_only() {
    let (client, seen) = faked(|method, path| match (method, path) {
        ("GET", "/v1/me/library/pins") => (200, PINS.into()),
        ("POST", _) => (204, String::new()),
        ("DELETE", _) => (204, String::new()),
        _ => (404, String::new()),
    });
    assert_eq!(client.library_pins().unwrap().len(), 2);
    let song = Item::Song(Song { library_id: Some("i.TestSong1".into()), ..Song::default() });
    client.pin(&song).unwrap();
    client.unpin(&song).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().map(|(m, p, _, b)| format!("{m} {p} {}", b.is_some())).collect::<Vec<_>>(), [
        "GET /v1/me/library/pins false",
        "POST /v1/me/library/pins/i.TestSong1 false",
        "DELETE /v1/me/library/pins/i.TestSong1 false",
    ]);
}
