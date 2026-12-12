//! The browsing side of Apple Music for parity with the web app: Home, New, Radio and charts as
//! pages of shelves, artist and album pages, library lists that live outside the synced mirror
//! (Recently Added, Artists, Made for You), stations, ratings and library edits.
//!
//! CONTRACT (v0.2.0 parity batch): the types and signatures here are fixed. The bodies are
//! implemented against the live API: the network glue is here, the mapping of Apple's answers in
//! `shelves` and the write requests in `requests` (built and tested without being sent). The UI
//! and ACTIONS tracks build against these types, with fakes in their tests.

use crate::api::check_id;
use crate::client::{clip, ORIGIN};
use crate::requests;
use crate::shelves;
use crate::wire;
use crate::{Album, Artist, Client, Playlist, Song};
use anyhow::{anyhow, bail, Result};
use std::thread::ScopedJoinHandle;

/// A radio station: live (Apple Music 1 and friends) or algorithmic (a personal, artist, genre or
/// mood station, which plays as a stream of ordinary songs from [`Client::station_next_tracks`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Station {
    pub id: String,
    pub name: String,
    /// A line under the name: the curator, "Live", the station's description.
    pub subtitle: String,
    /// A live broadcast (not a stream of songs).
    pub live: bool,
    pub artwork: Option<String>,
}

/// A browse category: a genre, or an editorial room (a mood, an activity, a decade).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Category {
    pub id: String,
    pub name: String,
    pub kind: CategoryKind,
    pub artwork: Option<String>,
}

/// What a [`Category`] opens: a genre's page (its charts and shelves) or an editorial room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CategoryKind {
    #[default]
    Genre,
    Room,
}

/// A radio show (a series of episodes) or one episode of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Show {
    pub id: String,
    pub name: String,
    /// The host, the show an episode belongs to, or its date.
    pub subtitle: String,
    /// One episode (playable on its own) rather than the series.
    pub episode: bool,
    pub artwork: Option<String>,
    pub duration_ms: Option<u64>,
}

/// One thing on a shelf.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Song(Song),
    Album(Album),
    Playlist(Playlist),
    Artist(Artist),
    Station(Station),
    Category(Category),
    Show(Show),
}

/// A titled row of items ("Recently Played", "Top Songs", "Similar Artists").
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shelf {
    pub title: String,
    pub items: Vec<Item>,
}

/// A screen of shelves: Home, New, Radio, Charts, an artist, the extras under an album.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    pub title: String,
    /// A line under the title (an artist's genre, an album's artist and year).
    pub subtitle: String,
    /// Editorial notes, plain text (an album's or artist's description); may be empty.
    pub notes: String,
    pub shelves: Vec<Shelf>,
}

/// A song's rating: Favourite (love), Suggest Less (dislike) or none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rating {
    Love,
    Dislike,
    #[default]
    None,
}

/// Who made a song: a role ("Producer", "Composer") and the people credited with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credit {
    pub role: String,
    pub names: Vec<String>,
}

/// The public link for an item on music.apple.com (Share and Copy Link), for `storefront`;
/// None for items without a catalogue id (library-only songs and uploaded files).
pub fn share_url(item: &Item, storefront: &str) -> Option<String> {
    // Storefronts are two-letter country codes; anything else makes no link.
    let sf = storefront.trim().to_ascii_lowercase();
    if sf.len() != 2 || !sf.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let (kind, id) = match item {
        Item::Song(s) => ("song", s.catalog_id.as_deref()?),
        Item::Album(a) => ("album", a.catalog_id.as_deref()?),
        Item::Playlist(p) => ("playlist", p.catalog_id.as_deref()?),
        Item::Artist(a) => ("artist", a.catalog_id.as_deref()?),
        Item::Station(s) => ("station", s.id.as_str()),
        Item::Category(_) | Item::Show(_) => return None,
    };
    let id = check_id(id).ok()?;
    Some(format!("{ORIGIN}/{sf}/{kind}/{id}"))
}

impl Client {
    /// Home: the personal recommendation shelves the web app shows (Recently Played, Made for
    /// You, Stations for You, More Like, New Releases for You, mood, genre and decade shelves,
    /// Replay: whichever Apple's recommendations send), in Apple's order. The web app's Top Picks
    /// come from the `listen-now` grouping, which answers HTTP 400 here, so they are not among them.
    pub fn home_page(&self) -> Result<Page> {
        // Three requests at once: the recommendations, and the two lists Home may lack.
        let list = [("limit", HOME_LIST)];
        let (recs, recent, heavy) = std::thread::scope(|s| {
            let recent = s.spawn(|| list_items(self, "/v1/me/recent/played", &list));
            let heavy = s.spawn(|| list_items(self, "/v1/me/history/heavy-rotation", &list));
            (recommendations(self), joined(recent), joined(heavy))
        });
        let mut err = None;
        let (recs, recent_at) = keep(recs, &mut err);
        let page = shelves::home(recs, recent_at, keep(recent, &mut err), keep(heavy, &mut err));
        finish(page, err)
    }

    /// New: the editorial shelves (new this week, trending, charts, DJ mixes, coming soon...).
    pub fn new_page(&self) -> Result<Page> {
        let path = format!("/v1/editorial/{}/groupings", storefront(self)?);
        let body = self
            .get_opt(&path, &[("platform", "web"), ("name", "music")])?
            .ok_or_else(|| anyhow!("Apple Music has no New page for this storefront"))?;
        Ok(Page { title: "New".into(), shelves: shelves::editorial_shelves(&body)?, ..Page::default() })
    }

    /// Radio: live stations, Stations for You (the personal station first), genre and mood
    /// stations.
    pub fn radio_page(&self) -> Result<Page> {
        let sf = storefront(self)?;
        let stations_path = format!("/v1/catalog/{sf}/stations");
        let editorial_path = format!("/v1/editorial/{sf}/groupings");
        let (editorial, personal, recs) = std::thread::scope(|s| {
            let personal = s.spawn(|| station_list(self, &stations_path, ("filter[identity]", "personal")));
            let recs = s.spawn(|| recommendations(self));
            let editorial = self
                .get_opt(&editorial_path, &[("platform", "web"), ("name", "radio")])
                .and_then(|b| b.map(|b| shelves::editorial_shelves(&b)).transpose())
                .map(Option::unwrap_or_default);
            (editorial, joined(personal), joined(recs))
        });
        let mut err = None;
        let editorial = keep(editorial, &mut err);
        let personal = keep(personal, &mut err);
        let (home, recent_at) = keep(recs, &mut err);
        let recommended = shelves::recommended_stations(&home, recent_at);
        // The live stations are asked for on their own only when the editorial page had none.
        let live = if shelves::has_live(&editorial) {
            Vec::new()
        } else {
            keep(station_list(self, &stations_path, ("filter[featured]", "apple-music-live-radio")), &mut err)
        };
        finish(shelves::radio(editorial, personal, recommended, live), err)
    }

    /// Charts: top songs, albums and playlists, and the daily and city chart playlists.
    pub fn charts_page(&self) -> Result<Page> {
        let path = format!("/v1/catalog/{}/charts", storefront(self)?);
        let q = [("types", "songs,albums,playlists"), ("with", "dailyGlobalTopCharts,cityCharts"), ("limit", CHART_LIMIT)];
        let body = self.get_opt(&path, &q)?.ok_or_else(|| anyhow!("Apple Music has no charts for this storefront"))?;
        shelves::charts(&body)
    }

    /// An artist's page from their catalogue id: latest release, top songs, essential albums,
    /// albums, singles and EPs, playlists, compilations, appears on, similar artists.
    pub fn artist_page(&self, artist_id: &str) -> Result<Page> {
        let path = format!("/v1/catalog/{}/artists/{}", storefront(self)?, check_id(artist_id)?);
        let views = shelves::ARTIST_VIEWS.join(",");
        let q = [("views", views.as_str()), ("extend", "editorialNotes,artistBio")];
        let body = self.get_opt(&path, &q)?.ok_or_else(|| anyhow!("Apple Music has no such artist"))?;
        shelves::artist_page(&body)
    }

    /// A catalogue album: the album, its tracks in order, and a page of the extras under it
    /// (notes, other versions, more by the artist, featured on, you might also like).
    pub fn album_page(&self, album_id: &str) -> Result<(Album, Vec<Song>, Page)> {
        let id = check_id(album_id)?;
        let path = format!("/v1/catalog/{}/albums/{id}", storefront(self)?);
        let views = shelves::ALBUM_VIEWS.join(",");
        let q = [("views", views.as_str()), ("extend", "editorialNotes")];
        let body = self.get_opt(&path, &q)?.ok_or_else(|| anyhow!("Apple Music has no such album"))?;
        let mut a = shelves::album_page(&body)?;
        if a.more_tracks {
            // A long album: its whole track list, page by page (what came with the album stays
            // if that fails).
            if let Ok(all) = self.album_tracks(id) {
                if all.len() > a.tracks.len() {
                    a.tracks = all;
                }
            }
        }
        Ok((a.album, a.tracks, a.page))
    }

    /// A catalogue (editorial or shared) playlist's tracks, in order.
    pub fn catalog_playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Song>> {
        let id = check_id(playlist_id)?;
        self.playlist_tracks(&Playlist { catalog_id: Some(id.to_string()), ..Playlist::default() })
    }

    /// Library: what was added most recently (albums and playlists), newest first.
    pub fn library_recently_added(&self, limit: usize) -> Result<Vec<Item>> {
        let mut out = Vec::new();
        let mut offset = 0usize;
        // Pages of unshowable items could go on; a hostile `next` chain cannot.
        let max_pages = limit.div_ceil(RECENTLY_ADDED_PAGE) * 2 + 2;
        for _ in 0..max_pages {
            if out.len() >= limit {
                break;
            }
            let n = (limit - out.len()).min(RECENTLY_ADDED_PAGE).to_string();
            let off = offset.to_string();
            let mut q = vec![("limit", n.as_str()), ("relate", "catalog")];
            if offset > 0 {
                q.push(("offset", off.as_str()));
            }
            let Some(body) = self.get_opt("/v1/me/library/recently-added", &q)? else { break };
            let page = shelves::items_page(&body)?;
            if page.raw == 0 {
                break;
            }
            let room = limit - out.len();
            out.extend(page.items.into_iter().take(room));
            match page.next {
                Some(next) if next > offset => offset = next,
                _ => break,
            }
        }
        Ok(out)
    }

    /// Library: every artist, sorted by name.
    pub fn library_artists(&self) -> Result<Vec<Artist>> {
        // `relate=catalog` brings each artist's catalogue id (for the artist page).
        let q = [("relate", "catalog")];
        let mut artists = self.all_pages("/v1/me/library/artists", &q, wire::artists_page, true, &mut |_, _| {})?;
        shelves::sort_artists(&mut artists);
        Ok(artists)
    }

    /// Library: the Made for You playlists (personal mixes, Replay).
    pub fn made_for_you(&self) -> Result<Vec<Playlist>> {
        let (library, recs) = std::thread::scope(|s| {
            let recs = s.spawn(|| recommendations(self));
            let q = [("filter[featured]", "made-for-you"), ("limit", "100")];
            let library = self
                .get_opt("/v1/me/library/playlists", &q)
                .and_then(|b| b.map(|b| wire::playlists_page(&b).map(|p| p.items)).transpose())
                .map(Option::unwrap_or_default);
            (library, joined(recs))
        });
        match (library, recs) {
            (Err(e), Err(_)) => Err(e),
            (library, recs) => {
                let home = recs.map(|(shelves, _)| shelves).unwrap_or_default();
                Ok(shelves::made_for_you(library.unwrap_or_default(), &home))
            }
        }
    }

    /// The station for a song, an artist or an album (Create Station); None when Apple has none.
    pub fn station_for(&self, item: &Item) -> Result<Option<Station>> {
        match item {
            Item::Station(s) => Ok(Some(s.clone())),
            Item::Playlist(_) | Item::Category(_) | Item::Show(_) => Ok(None),
            Item::Song(s) => {
                let id = match (&s.catalog_id, &s.library_id) {
                    (Some(id), _) => Some(id.clone()),
                    (None, Some(lib)) => catalog_song(self, lib)?,
                    (None, None) => None,
                };
                match id {
                    Some(id) => related_station(self, "songs", &id),
                    None => Ok(None),
                }
            }
            Item::Artist(a) => match a.catalog_id.as_deref() {
                Some(id) => related_station(self, "artists", id),
                None => Ok(None),
            },
            // Albums have no station of their own: the album artist's station plays.
            Item::Album(a) => {
                let Some(id) = a.catalog_id.as_deref() else { return Ok(None) };
                let path = format!("/v1/catalog/{}/albums/{}/artists", storefront(self)?, check_id(id)?);
                let artist = match self.get_opt(&path, &[])? {
                    Some(body) => shelves::first_id(&body, "artists")?,
                    None => None,
                };
                match artist {
                    Some(artist) => related_station(self, "artists", &artist),
                    None => Ok(None),
                }
            }
        }
    }

    /// The next songs of an algorithmic station (call again for more). A live station has none.
    pub fn station_next_tracks(&self, station_id: &str) -> Result<Vec<Song>> {
        let req = requests::next_tracks_request(station_id, STATION_BATCH)?;
        let (status, body) = self.request(&req)?;
        match status {
            200 | 201 => shelves::songs(&body),
            204 | 404 => Ok(Vec::new()),
            _ => bail!("POST {}: HTTP {status}: {}", req.path, clip(&body, 200)),
        }
    }

    /// A song's rating.
    pub fn song_rating(&self, song_id: &str) -> Result<Rating> {
        let id = check_id(song_id)?;
        let kind = if id.starts_with("i.") { "library-songs" } else { "songs" };
        match self.get_opt(&format!("/v1/me/ratings/{kind}"), &[("ids", id)])? {
            Some(body) => shelves::rating(&body),
            None => Ok(Rating::None),
        }
    }

    /// Rates an item (a song, album or playlist): Favourite, Suggest Less, or clears it.
    pub fn rate(&self, item: &Item, rating: Rating) -> Result<()> {
        self.write(&requests::rate_request(item, rating)?).map(drop)
    }

    /// Adds a catalogue song, album or playlist to the library.
    pub fn add_to_library(&self, item: &Item) -> Result<()> {
        self.write(&requests::add_to_library_request(item)?).map(drop)
    }

    /// Deletes a library song, album or playlist from the library.
    pub fn delete_from_library(&self, item: &Item) -> Result<()> {
        self.write(&requests::delete_from_library_request(item)?).map(drop)
    }

    /// Appends songs (by catalogue or library id) to an editable library playlist.
    pub fn add_to_playlist(&self, playlist_library_id: &str, songs: &[Song]) -> Result<()> {
        self.write(&requests::add_to_playlist_request(playlist_library_id, songs)?).map(drop)
    }

    /// Creates a library playlist, optionally with songs; returns it.
    pub fn create_playlist(&self, name: &str, description: &str, songs: &[Song]) -> Result<Playlist> {
        let body = self.write(&requests::create_playlist_request(name, description, songs)?)?;
        // Apple answers with the new playlist; should it not, the playlist is described from
        // what was asked (without its id: the next library sync brings that).
        Ok(shelves::created_playlist(&body).unwrap_or_else(|| Playlist {
            name: name.trim().to_string(),
            description: Some(description.trim().to_string()).filter(|d| !d.is_empty()),
            can_edit: true,
            ..Playlist::default()
        }))
    }

    /// A song's credits (View Credits).
    pub fn song_credits(&self, song_id: &str) -> Result<Vec<Credit>> {
        let Some(id) = catalog_song(self, song_id)? else { return Ok(Vec::new()) };
        let path = format!("/v1/catalog/{}/songs/{id}/credits", storefront(self)?);
        match self.get_opt(&path, &[])? {
            Some(body) => shelves::credits(&body),
            None => Ok(Vec::new()),
        }
    }

    /// The catalogue ids of a song's artist and album (Go to Artist, Go to Album).
    pub fn song_links(&self, song_id: &str) -> Result<(Option<String>, Option<String>)> {
        let Some(id) = catalog_song(self, song_id)? else { return Ok((None, None)) };
        let path = format!("/v1/catalog/{}/songs/{id}", storefront(self)?);
        match self.get_opt(&path, &[])? {
            Some(body) => shelves::song_links(&body),
            None => Ok((None, None)),
        }
    }
}

// ---- helpers (network glue; the mapping itself is in `shelves`, the requests in `requests`) -----

/// Recently Played and Heavy Rotation items asked for on Home.
const HOME_LIST: &str = "10";
/// Items per chart (Apple's largest).
const CHART_LIMIT: &str = "50";
/// Largest page of Recently Added.
const RECENTLY_ADDED_PAGE: usize = 25;
/// Songs asked of a station at a time.
const STATION_BATCH: u32 = 10;

/// The account's storefront, checked before it goes into a path.
fn storefront(c: &Client) -> Result<&str> {
    let sf = c.storefront.as_str();
    if sf.is_empty() || !sf.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("no Apple Music storefront is known for this account");
    }
    Ok(sf)
}

/// The answer of a worker thread; a panic in it is an error, not a crash.
fn joined<T>(h: ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    h.join().unwrap_or_else(|_| Err(anyhow!("a page worker failed")))
}

/// The value, or its default with the first error kept (a page shows what did load).
fn keep<T: Default>(r: Result<T>, first_err: &mut Option<anyhow::Error>) -> T {
    r.unwrap_or_else(|e| {
        first_err.get_or_insert(e);
        T::default()
    })
}

/// A page that came out empty because a request failed reports that failure.
fn finish(page: Page, err: Option<anyhow::Error>) -> Result<Page> {
    match err {
        Some(e) if page.shelves.is_empty() => Err(e),
        _ => Ok(page),
    }
}

/// Home's recommendation shelves and the index of Recently Played among them.
fn recommendations(c: &Client) -> Result<(Vec<Shelf>, Option<usize>)> {
    match c.get_opt("/v1/me/recommendations", &[])? {
        Some(body) => shelves::recommendations(&body),
        None => Ok((Vec::new(), None)),
    }
}

/// The items of one page of a plain list endpoint; nothing when it is not there.
fn list_items(c: &Client, path: &str, query: &[(&str, &str)]) -> Result<Vec<Item>> {
    match c.get_opt(path, query)? {
        Some(body) => Ok(shelves::items_page(&body)?.items),
        None => Ok(Vec::new()),
    }
}

/// The stations of a station list query (`filter[identity]=personal`, ...).
fn station_list(c: &Client, path: &str, filter: (&str, &str)) -> Result<Vec<Station>> {
    match c.get_opt(path, &[filter])? {
        Some(body) => shelves::stations(&body),
        None => Ok(Vec::new()),
    }
}

/// The station of a catalogue song or artist (`/songs/{id}/station`); None when it has none.
fn related_station(c: &Client, kind: &str, id: &str) -> Result<Option<Station>> {
    let path = format!("/v1/catalog/{}/{kind}/{}/station", storefront(c)?, check_id(id)?);
    match c.get_opt(&path, &[])? {
        Some(body) => shelves::first_station(&body),
        None => Ok(None),
    }
}

/// A song's catalogue id: a catalogue id as it is, a library id (`i.`) through its catalogue
/// relationship; None for a library song that is not in the catalogue (an upload).
fn catalog_song(c: &Client, song_id: &str) -> Result<Option<String>> {
    let id = check_id(song_id)?;
    if !id.starts_with("i.") {
        return Ok(Some(id.to_string()));
    }
    match c.get_opt(&format!("/v1/me/library/songs/{id}/catalog"), &[])? {
        Some(body) => Ok(shelves::first_id(&body, "songs")?.filter(|i| check_id(i).is_ok())),
        None => Ok(None),
    }
}
