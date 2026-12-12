//! Live checks of the browsing side against the real Apple Music API. Ignored by default; they
//! need a user token. From PowerShell:
//!
//! ```text
//! .\build.ps1 test --release -p prestissimo-apple --test live_browse '--' --ignored --nocapture --test-threads=1
//! ```
//!
//! Read only: every request is a GET (about 25 in all). Nothing is rated, added, deleted or
//! edited, and no station is advanced (`station_next_tracks` is a POST: not called here).
//! Output is counts and kinds only: no titles, names, ids or tokens are printed. The album and
//! artist looked at come from the public charts, not from the user's library.

use prestissimo_apple::browse::{Item, Page};
use prestissimo_apple::Client;

fn kind(i: &Item) -> &'static str {
    match i {
        Item::Song(_) => "song",
        Item::Album(_) => "album",
        Item::Playlist(_) => "playlist",
        Item::Artist(_) => "artist",
        Item::Station(s) if s.live => "live-station",
        Item::Station(_) => "station",
        Item::Category(_) => "category",
        Item::Show(s) if s.episode => "episode",
        Item::Show(_) => "show",
    }
}

fn summary(label: &str, p: &Page) {
    let mut kinds: Vec<&str> = p.shelves.iter().flat_map(|s| s.items.iter().map(kind)).collect();
    kinds.sort_unstable();
    kinds.dedup();
    println!(
        "{label}: {} shelves, items per shelf {:?}, untitled shelves {}, kinds {kinds:?}, title {} chars, subtitle {} chars, notes {} chars",
        p.shelves.len(),
        p.shelves.iter().map(|s| s.items.len()).collect::<Vec<_>>(),
        p.shelves.iter().filter(|s| s.title.is_empty()).count(),
        p.title.chars().count(),
        p.subtitle.chars().count(),
        p.notes.chars().count(),
    );
}

#[test]
#[ignore = "hits the live Apple Music API; needs PRESTISSIMO_USER_TOKEN or a saved sign-in"]
fn live_browse_read_only() {
    let c = Client::new().expect("client");

    for (label, page) in [("home", c.home_page()), ("new", c.new_page()), ("radio", c.radio_page())] {
        let page = page.unwrap_or_else(|e| panic!("{label}: {e:#}"));
        summary(label, &page);
        assert!(!page.shelves.is_empty(), "{label} has shelves");
        assert!(page.shelves.iter().all(|s| !s.items.is_empty()), "{label}: no empty shelves");
    }

    let charts = c.charts_page().expect("charts");
    summary("charts", &charts);
    assert!(charts.shelves.len() >= 3, "songs, albums and playlists at least");

    // A public album and song from the charts.
    let items = || charts.shelves.iter().flat_map(|s| s.items.iter());
    let album_id = items().find_map(|i| match i {
        Item::Album(a) => a.catalog_id.clone(),
        _ => None,
    });
    let album_id = album_id.expect("an album on the charts");
    let (album, tracks, extras) = c.album_page(&album_id).expect("album page");
    println!(
        "album: name {}, tracks {} (playable {}), track_count {:?}",
        !album.name.is_empty(),
        tracks.len(),
        tracks.iter().filter(|t| t.catalog_id.is_some()).count(),
        album.track_count
    );
    summary("album extras", &extras);
    assert!(!tracks.is_empty());

    let song = tracks.iter().find(|t| t.catalog_id.is_some()).expect("a playable track").clone();
    let song_id = song.catalog_id.clone().unwrap();
    let (artist_id, linked_album) = c.song_links(&song_id).expect("song links");
    println!("song links: artist {}, album {}", artist_id.is_some(), linked_album.is_some());
    assert!(artist_id.is_some() && linked_album.is_some());

    let artist = c.artist_page(artist_id.as_deref().unwrap()).expect("artist page");
    summary("artist", &artist);
    assert!(!artist.shelves.is_empty());

    let station = c.station_for(&Item::Song(song.clone())).expect("song station");
    println!("song station: {}, live {:?}", station.is_some(), station.as_ref().map(|s| s.live));
    let credits = c.song_credits(&song_id).expect("credits");
    println!("credits: {} roles, {} names", credits.len(), credits.iter().map(|c| c.names.len()).sum::<usize>());
    let rating = c.song_rating(&song_id).expect("rating (read only)");
    println!("rating read: ok ({})", if rating == Default::default() { "none" } else { "set" });

    let added = c.library_recently_added(30).expect("recently added");
    let mut kinds: Vec<&str> = added.iter().map(kind).collect();
    kinds.sort_unstable();
    kinds.dedup();
    println!("recently added: {} items, kinds {kinds:?}", added.len());

    let artists = c.library_artists().expect("library artists");
    println!(
        "library artists: {}, with catalogue id {}, sorted {}",
        artists.len(),
        artists.iter().filter(|a| a.catalog_id.is_some()).count(),
        artists.windows(2).all(|w| w[0].name.to_lowercase() <= w[1].name.to_lowercase())
    );

    let mfy = c.made_for_you().expect("made for you");
    println!(
        "made for you: {} playlists, in library {}, catalogue {}",
        mfy.len(),
        mfy.iter().filter(|p| p.library_id.is_some()).count(),
        mfy.iter().filter(|p| p.catalog_id.is_some()).count()
    );
}

/// The one POST the browse code makes that only reads: a station's next songs. Run by hand.
#[test]
#[ignore = "hits the live Apple Music API"]
fn a_station_from_the_radio_page_hands_out_playable_songs() {
    let client = prestissimo_apple::Client::new().expect("client");
    let radio = client.radio_page().expect("radio page");
    let station = radio
        .shelves
        .iter()
        .flat_map(|s| s.items.iter())
        .find_map(|i| match i {
            prestissimo_apple::browse::Item::Station(s) if !s.live => Some(s.clone()),
            _ => None,
        })
        .expect("an algorithmic station on the Radio page");
    let songs = client.station_next_tracks(&station.id).expect("next tracks");
    let playable = songs.iter().filter(|s| s.catalog_id.is_some()).count();
    println!("station next tracks: {} songs, {playable} playable", songs.len());
    assert!(playable > 0, "a station must hand out playable songs");
    let again = client.station_next_tracks(&station.id).expect("next tracks again");
    println!("asked again: {} more songs", again.len());
    assert!(!again.is_empty(), "asking again gives more");
}
