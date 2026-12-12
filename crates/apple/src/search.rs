//! The rest of the web app's search, and what goes with it: one catalogue request per query that
//! answers every kind at once (Top Results, artists, albums, songs, playlists, stations and radio
//! shows), the browse categories shown while the search box is empty (Apple's own categories and
//! the genres), the pages they open (a genre's charts and editorial room, an editorial room),
//! Home's Top Picks for You, and favouriting an artist.
//!
//! The mapping of Apple's answers is pure (a body in, the types out) and tested on synthetic
//! fixtures; the network glue is tested on [`Client::faked`]. Favouriting an artist changes the
//! user's own account: tests build and inspect that request, they never send it.
//!
//! A [`Category`]'s `id` says what it opens: a genre's id ([`CategoryKind::Genre`]); for a room
//! ([`CategoryKind::Room`]) the kind of editorial resource and its id, as `curator.<id>` (a
//! browse category such as "Apple Music Chill": its page is the curator's grouping),
//! `grouping.<id>`, `multiroom.<id>` or `room.<id>`, or `charts` for the charts page.
//! [`category_key`] turns one into the page key the app opens.

use crate::api::check_id;
use crate::browse::{Category, CategoryKind, Item, Page, Shelf, Show, Station};
use crate::client::{clip, Client};
use crate::models::{Album, Artist, Playlist, Song};
use crate::requests::{Method, Request};
use crate::shelves;
use crate::wire;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

/// Top Results shown, at most (the web app's grid holds about this many).
pub const TOP_RESULTS: usize = 6;
/// The kinds one search asks for. Radio shows are `apple-curators` of kind "Show".
pub const SEARCH_TYPES: &str = "songs,albums,artists,playlists,stations,apple-curators";
/// Items per chart on a genre's page.
const CHART_LIMIT: &str = "50";
/// The page key of the charts (the app's own key for them).
pub const CHARTS_KEY: &str = "charts";
/// How a genre's page key starts ("genre:20").
pub const GENRE_PREFIX: &str = "genre:";
/// How a room's page key starts ("room:curator.976439548").
pub const ROOM_PREFIX: &str = "room:";
/// The title of the categories shelf when Apple names none.
pub const CATEGORIES: &str = "Browse Categories";
/// The title of the genres shelf.
pub const GENRES: &str = "Genres";

/// Apple Music's answer to one search, every kind at once, each in Apple's order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchAnswer {
    /// Top Results: the best matches of any kind, at most [`TOP_RESULTS`].
    pub top: Vec<Item>,
    pub songs: Vec<Song>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
    pub stations: Vec<Station>,
    /// Radio shows (a series of episodes).
    pub shows: Vec<Show>,
}

impl SearchAnswer {
    /// Nothing of any kind.
    pub fn is_empty(&self) -> bool {
        self.top.is_empty()
            && self.songs.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
            && self.stations.is_empty()
            && self.shows.is_empty()
    }
}

/// The page key a category opens: `genre:<id>`, `charts`, or `room:<kind>.<id>`.
pub fn category_key(c: &Category) -> String {
    match c.kind {
        CategoryKind::Genre => format!("{GENRE_PREFIX}{}", c.id),
        CategoryKind::Room if c.id == CHARTS_KEY => CHARTS_KEY.to_string(),
        CategoryKind::Room => format!("{ROOM_PREFIX}{}", c.id),
    }
}

// ---- requests ------------------------------------------------------------------------------------

/// The one search request: `GET /v1/catalog/{sf}/search?term=...&types=...&with=topResults&limit=N`.
pub(crate) fn search_request(storefront: &str, term: &str, limit: u32) -> Result<Request> {
    let sf = checked_storefront(storefront)?;
    let limit = limit.clamp(1, 25).to_string();
    let query = [("term", term.trim()), ("types", SEARCH_TYPES), ("with", "topResults"), ("limit", limit.as_str())];
    Ok(Request::get(&format!("/v1/catalog/{sf}/search"), &query))
}

/// Favourite an artist (`on`) or remove them from Favourites: the web app's favourites
/// endpoint, `POST /v1/me/favorites?ids[artists]=<id>` (`DELETE` to remove).
pub(crate) fn favourite_artist_request(artist_id: &str, on: bool) -> Result<Request> {
    let id = check_id(artist_id)?;
    if id.starts_with("r.") || id.starts_with("i.") {
        bail!("only artists on Apple Music can be favourited");
    }
    let method = if on { Method::Post } else { Method::Delete };
    Ok(Request { method, path: "/v1/me/favorites".into(), query: vec![("ids[artists]".into(), id.to_string())], body: None })
}

/// Home's recommendations as the web app asks for them (`name=listen-now`), which start with
/// Top Picks for You. Apple needs the platform and the UTC offset here.
pub(crate) fn listen_now_request(offset: &str) -> Request {
    Request::get("/v1/me/recommendations", &[("name", "listen-now"), ("platform", "web"), ("timezone", offset)])
}

/// The search landing's categories (`/v1/recommendations/{sf}?name=search-landing`).
pub(crate) fn landing_request(storefront: &str) -> Result<Request> {
    let sf = checked_storefront(storefront)?;
    let query = [
        ("name", "search-landing"),
        ("platform", "web"),
        ("omit[resource]", "autos"),
        ("types", "activities,apple-curators,editorial-items"),
    ];
    Ok(Request::get(&format!("/v1/recommendations/{sf}"), &query))
}

fn checked_storefront(sf: &str) -> Result<&str> {
    if sf.is_empty() || !sf.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("no Apple Music storefront is known for this account");
    }
    Ok(sf)
}

/// This machine's UTC offset, as Apple's `timezone` parameter wants it ("+11:00", "-05:30");
/// "+00:00" when it cannot be read.
pub fn utc_offset() -> String {
    format_offset(local_offset_minutes().unwrap_or(0))
}

/// Minutes east of UTC as "+HH:MM" or "-HH:MM".
pub fn format_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs().min(14 * 60);
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

/// Minutes east of UTC now (daylight saving included), from Windows' time zone settings.
#[cfg(windows)]
fn local_offset_minutes() -> Option<i32> {
    #[repr(C)]
    struct SystemTime([u16; 8]);
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTime,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTime,
        daylight_bias: i32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
    }
    let mut info = TimeZoneInformation {
        bias: 0,
        standard_name: [0; 32],
        standard_date: SystemTime([0; 8]),
        standard_bias: 0,
        daylight_name: [0; 32],
        daylight_date: SystemTime([0; 8]),
        daylight_bias: 0,
    };
    // SAFETY: GetTimeZoneInformation fills a TIME_ZONE_INFORMATION it is given a pointer to;
    // `info` has that exact layout and lives for the call.
    let which = unsafe { GetTimeZoneInformation(&mut info) };
    let bias = match which {
        0 => info.bias,
        1 => info.bias + info.standard_bias,
        2 => info.bias + info.daylight_bias,
        _ => return None,
    };
    Some(-bias)
}

#[cfg(not(windows))]
fn local_offset_minutes() -> Option<i32> {
    None
}

// ---- mapping -------------------------------------------------------------------------------------

fn parse(body: &str, what: &str) -> Result<Value> {
    serde_json::from_str(body).with_context(|| format!("{what}: response is not JSON"))
}

/// A non-empty string (a number as its text).
fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A title: a string, or an object with `stringForDisplay`.
fn display(v: Option<&Value>) -> Option<String> {
    let v = v?;
    text(Some(v)).or_else(|| text(v.get("stringForDisplay")))
}

fn artwork(v: &Value) -> Option<String> {
    v.pointer("/attributes/artwork/url").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_string)
}

/// The array at `pointer`, taken out of `v`.
fn take_array(v: &mut Value, pointer: &str) -> Vec<Value> {
    match v.pointer_mut(pointer).map(Value::take) {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    }
}

/// A radio show: an `apple-curators` resource of kind "Show" ("The Zane Lowe Show").
pub(crate) fn show(v: &Value) -> Option<Show> {
    if v.get("type").and_then(Value::as_str) != Some("apple-curators") {
        return None;
    }
    let a = v.get("attributes")?;
    if !a.get("kind").and_then(Value::as_str).is_some_and(|k| k.eq_ignore_ascii_case("show")) {
        return None;
    }
    let notes = a.get("editorialNotes");
    let subtitle = [a.get("showHostName"), notes.and_then(|n| n.get("tagline")), notes.and_then(|n| n.get("short"))]
        .into_iter()
        .find_map(text)
        .map(|s| shelves::plain_text(&s))
        .unwrap_or_default();
    Some(Show {
        id: text(v.get("id"))?,
        name: text(a.get("name")).unwrap_or_default(),
        subtitle,
        episode: false,
        artwork: artwork(v),
        duration_ms: None,
    })
}

/// One resource of a mixed list (Top Results) as an item: what shelves show, or a radio show.
fn mixed_item(v: Value) -> Option<Item> {
    let as_show = show(&v);
    shelves::item(v).or(as_show.map(Item::Show))
}

/// Maps the answer of [`search_request`]. A kind missing from the answer is an empty list;
/// albums, artists and playlists without an id are left out (nothing could open them).
pub(crate) fn search_answer(body: &str) -> Result<SearchAnswer> {
    let mut v = parse(body, "search")?;
    let mut section = |name: &str| v.pointer_mut(&format!("/results/{name}/data")).map(Value::take);
    let songs = wire::items_from_value(section("songs")).into_iter().filter_map(wire::song).collect();
    let albums = wire::items_from_value(section("albums")).into_iter().filter_map(wire::album).filter(|a| a.catalog_id.is_some()).collect();
    let artists = wire::items_from_value(section("artists")).into_iter().filter_map(wire::artist).filter(|a| a.catalog_id.is_some()).collect();
    let playlists =
        wire::items_from_value(section("playlists")).into_iter().filter_map(wire::playlist).filter(|p| p.catalog_id.is_some()).collect();
    let list = |v: Option<Value>| match v {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    };
    // Stations and curators as shelves read them: a radio show's episode (a station of one
    // show) and a show itself go with the shows, the rest of the stations with the stations.
    let (mut stations, mut shows) = (Vec::new(), Vec::new());
    for v in list(section("stations")).into_iter().chain(list(section("apple-curators"))) {
        match mixed_item(v) {
            Some(Item::Station(s)) => stations.push(s),
            Some(Item::Show(s)) => shows.push(s),
            _ => {}
        }
    }
    let top = list(section("topResults")).into_iter().filter_map(mixed_item).take(TOP_RESULTS).collect();
    Ok(SearchAnswer { top, songs, albums, artists, playlists, stations, shows })
}

/// A browse category of the search landing: an Apple curator (a category such as "Apple Music
/// Pop"), or an editorial item that links to a room, a multi-room, a curator or the charts.
fn landing_category(v: &Value) -> Option<Category> {
    let id = text(v.get("id"))?;
    let a = v.get("attributes");
    let name = |a: Option<&Value>| {
        a.and_then(|a| text(a.get("name")).or_else(|| display(a.get("title"))).or_else(|| text(a.pointer("/editorialNotes/name"))))
    };
    let art = artwork(v);
    match v.get("type").and_then(Value::as_str)? {
        "apple-curators" => {
            // A radio show is not a category (the search lists shows on their own).
            if a.and_then(|a| a.get("kind")).and_then(Value::as_str).is_some_and(|k| k.eq_ignore_ascii_case("show")) {
                return None;
            }
            check_id(&id).ok()?;
            Some(Category { id: format!("curator.{id}"), name: name(a)?, kind: CategoryKind::Room, artwork: art })
        }
        "editorial-items" => {
            let url = a.and_then(|a| a.pointer("/link/url")).and_then(Value::as_str).unwrap_or_default();
            let (kind, id) = linked(url)?;
            Some(Category { id, name: name(a)?, kind, artwork: art })
        }
        _ => None,
    }
}

/// What an editorial item's link opens, as a category's kind and id: a room, a multi-room, a
/// curator, a grouping, a genre, or the charts (`viewTop` with no genre, or the whole store's).
fn linked(url: &str) -> Option<(CategoryKind, String)> {
    let lower = url.to_ascii_lowercase();
    if lower.contains("viewtop") || lower.contains("/charts") {
        let genre = lower.split(['?', '&']).find_map(|p| p.strip_prefix("genreid=")).unwrap_or("");
        return Some(match genre {
            "" | "34" => (CategoryKind::Room, CHARTS_KEY.to_string()),
            g => (CategoryKind::Genre, check_id(g).ok()?.to_string()),
        });
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let last = check_id(segments.last()?).ok()?;
    let kind = segments.iter().rev().skip(1).find_map(|s| match *s {
        "multi-room" => Some("multiroom"),
        "room" => Some("room"),
        "curator" => Some("curator"),
        "grouping" => Some("grouping"),
        "genre" => Some("genre"),
        _ => None,
    })?;
    if !last.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(match kind {
        "genre" => (CategoryKind::Genre, last.to_string()),
        kind => (CategoryKind::Room, format!("{kind}.{last}")),
    })
}

/// The categories of the search landing, in Apple's order, without repeats; the charts are
/// always among them (first, when Apple's list has no link to them).
pub(crate) fn landing_categories(body: &str) -> Result<(String, Vec<Category>)> {
    let mut v = parse(body, "search landing")?;
    let mut title = None;
    let mut out: Vec<Category> = Vec::new();
    for mut group in take_array(&mut v, "/data") {
        if title.is_none() {
            title = display(group.pointer("/attributes/title"));
        }
        for item in take_array(&mut group, "/relationships/contents/data") {
            if let Some(c) = landing_category(&item) {
                if !out.iter().any(|o| o.id == c.id && o.kind == c.kind) {
                    out.push(c);
                }
            }
        }
    }
    if !out.iter().any(|c| c.kind == CategoryKind::Room && c.id == CHARTS_KEY) {
        out.insert(0, charts_category());
    }
    Ok((title.unwrap_or_else(|| CATEGORIES.to_string()), out))
}

/// The charts, as a category.
pub fn charts_category() -> Category {
    Category { id: CHARTS_KEY.into(), name: "Charts".into(), kind: CategoryKind::Room, artwork: None }
}

/// The genres of `/v1/catalog/{sf}/genres`, without the root genre (the whole store, "Music",
/// the one with no parent).
pub(crate) fn genre_categories(body: &str) -> Result<Vec<Category>> {
    let v = parse(body, "genres")?;
    let data = v.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let has_parents = data.iter().any(|g| g.pointer("/attributes/parentId").is_some());
    Ok(data
        .iter()
        .filter(|g| g.get("type").and_then(Value::as_str).is_none_or(|t| t == "genres"))
        .filter(|g| !has_parents || g.pointer("/attributes/parentId").is_some())
        .filter_map(|g| {
            let id = text(g.get("id"))?;
            check_id(&id).ok()?;
            let name = text(g.pointer("/attributes/name"))?;
            Some(Category { id, name, kind: CategoryKind::Genre, artwork: None })
        })
        .collect())
}

/// The browse page: the categories shelf, then the genres shelf (empty ones left out).
pub(crate) fn browse_page(categories: (String, Vec<Category>), genres: Vec<Category>) -> Page {
    let mut shelves = Vec::new();
    let (title, categories) = categories;
    if !categories.is_empty() {
        shelves.push(Shelf { title, items: categories.into_iter().map(Item::Category).collect() });
    }
    if !genres.is_empty() {
        shelves.push(Shelf { title: GENRES.into(), items: genres.into_iter().map(Item::Category).collect() });
    }
    Page { title: "Browse".into(), shelves, ..Page::default() }
}

/// The title of an editorial answer's first resource (a grouping's, a room's).
fn editorial_title(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let a = v.pointer("/data/0/attributes")?;
    display(a.get("title")).or_else(|| display(a.get("name")))
}

/// An editorial room's page (a grouping, a multi-room or a room): its title and shelves.
pub(crate) fn editorial_page(body: &str) -> Result<Page> {
    let shelves = shelves::editorial_shelves(body)?;
    Ok(Page { title: editorial_title(body).unwrap_or_default(), shelves, ..Page::default() })
}

/// A genre's page: its charts first, then its editorial room's shelves (either may be missing);
/// the room's title names the page.
pub(crate) fn genre_page(charts: Option<Page>, room: Option<Page>) -> Page {
    let mut page = Page::default();
    if let Some(c) = charts {
        page.shelves.extend(c.shelves);
    }
    if let Some(r) = room {
        page.title = r.title;
        page.notes = r.notes;
        page.shelves.extend(r.shelves);
    }
    page
}

/// The grouping of an Apple curator (`/v1/catalog/{sf}/apple-curators/{id}`): its id, and the
/// curator's name.
pub(crate) fn curator_grouping(body: &str) -> Result<(Option<String>, String)> {
    let v = parse(body, "curator")?;
    let d = v.pointer("/data/0").ok_or_else(|| anyhow!("no curator in the answer"))?;
    let grouping = d
        .pointer("/relationships/grouping/data")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find_map(|g| text(g.get("id"))))
        .filter(|id| check_id(id).is_ok());
    Ok((grouping, text(d.pointer("/attributes/name")).unwrap_or_default()))
}

/// Top Picks for You: the first group of the `listen-now` recommendations when it is Apple's hero
/// shelf of picks (a music recommendation shown as a hero shelf), with what it holds.
pub(crate) fn top_picks(body: &str) -> Result<Option<Shelf>> {
    let mut v = parse(body, "listen now")?;
    let mut groups = take_array(&mut v, "/data");
    let Some(first) = groups.first_mut() else { return Ok(None) };
    let a = first.get("attributes");
    let hero = a.and_then(|a| a.pointer("/display/kind")).and_then(Value::as_str).is_some_and(|k| k.ends_with("HeroShelf"));
    let picks = a.and_then(|a| a.get("kind")).and_then(Value::as_str) == Some("music-recommendations");
    if !hero || !picks {
        return Ok(None);
    }
    let title = display(a.and_then(|a| a.get("title"))).unwrap_or_else(|| "Top Picks for You".into());
    let items: Vec<Item> = take_array(first, "/relationships/contents/data").into_iter().filter_map(mixed_item).collect();
    Ok((!items.is_empty()).then_some(Shelf { title, items }))
}

/// Home with Top Picks for You first (unless Home already has a shelf of that name). When Home
/// itself could not be loaded, the picks alone make it.
pub fn with_top_picks(home: Result<Page>, picks: Result<Option<Shelf>>) -> Result<Page> {
    let picks = picks.ok().flatten();
    match (home, picks) {
        (Ok(mut page), Some(shelf)) => {
            if !page.shelves.iter().any(|s| s.title.eq_ignore_ascii_case(&shelf.title)) {
                page.shelves.insert(0, shelf);
            }
            Ok(page)
        }
        (Ok(page), None) => Ok(page),
        (Err(_), Some(shelf)) => Ok(Page { title: "Home".into(), shelves: vec![shelf], ..Page::default() }),
        (Err(e), None) => Err(e),
    }
}

// ---- the network glue ------------------------------------------------------------------------------

impl Client {
    /// One catalogue search for every kind: Top Results, songs, albums, artists, playlists,
    /// stations and radio shows, `limit` of each (1 to 25).
    pub fn search_all(&self, term: &str, limit: u32) -> Result<SearchAnswer> {
        if term.trim().is_empty() {
            return Ok(SearchAnswer::default());
        }
        let req = search_request(&self.storefront, term, limit)?;
        match self.get_request(&req)? {
            Some(body) => search_answer(&body),
            None => Ok(SearchAnswer::default()),
        }
    }

    /// The categories shown while the search box is empty: Apple's browse categories (the
    /// charts among them) and the genres, as one page of two shelves.
    pub fn browse_categories(&self) -> Result<Page> {
        let sf = checked_storefront(&self.storefront)?;
        let landing = landing_request(sf)?;
        let genres = Request::get(&format!("/v1/catalog/{sf}/genres"), &[("limit", "100")]);
        let (categories, genres) = std::thread::scope(|s| {
            let g = s.spawn(|| self.get_request(&genres)?.map(|b| genre_categories(&b)).transpose());
            let c = self.get_request(&landing).and_then(|b| b.map(|b| landing_categories(&b)).transpose());
            (c, g.join().unwrap_or_else(|_| Err(anyhow!("a page worker failed"))))
        });
        match (categories, genres) {
            (Err(e), Err(_)) => Err(e),
            (categories, genres) => {
                let categories = categories.ok().flatten().unwrap_or_else(|| (CATEGORIES.to_string(), vec![charts_category()]));
                Ok(browse_page(categories, genres.ok().flatten().unwrap_or_default()))
            }
        }
    }

    /// A genre's page: its charts (top songs, albums and playlists) and its editorial room.
    pub fn genre_page(&self, genre_id: &str) -> Result<Page> {
        let id = check_id(genre_id)?;
        let sf = checked_storefront(&self.storefront)?;
        let charts = Request::get(&format!("/v1/catalog/{sf}/charts"), &[("genre", id), ("types", "songs,albums,playlists"), ("limit", CHART_LIMIT)]);
        let room = Request::get(&format!("/v1/editorial/{sf}/groupings"), &[("platform", "web"), ("genre", id)]);
        let (charts, room) = std::thread::scope(|s| {
            let r = s.spawn(|| self.get_request(&room)?.map(|b| editorial_page(&b)).transpose());
            let c = self.get_request(&charts).and_then(|b| b.map(|b| shelves::charts(&b)).transpose());
            (c, r.join().unwrap_or_else(|_| Err(anyhow!("a page worker failed"))))
        });
        // Whatever loaded shows; with nothing at all, the first failure says why.
        let first_err = match (&charts, &room) {
            (Err(e), _) | (_, Err(e)) => Some(anyhow!("{e:#}")),
            _ => None,
        };
        let page = genre_page(charts.ok().flatten(), room.ok().flatten());
        if page.shelves.is_empty() {
            return Err(first_err.unwrap_or_else(|| anyhow!("Apple Music has nothing for this genre here")));
        }
        Ok(page)
    }

    /// An editorial room's page by its category id (`curator.<id>`, `grouping.<id>`,
    /// `multiroom.<id>`, `room.<id>`; see the module docs).
    pub fn room_page(&self, room: &str) -> Result<Page> {
        let sf = checked_storefront(&self.storefront)?;
        let (kind, id) = room.trim().split_once('.').ok_or_else(|| anyhow!("there is no room called {}", clip(room, 40)))?;
        let id = check_id(id)?;
        let web = [("platform", "web")];
        let path = match kind {
            "curator" => {
                let body = self.get_request(&Request::get(&format!("/v1/catalog/{sf}/apple-curators/{id}"), &[]))?;
                let (grouping, name) = curator_grouping(&body.ok_or_else(|| anyhow!("Apple Music has no such category"))?)?;
                let Some(grouping) = grouping else {
                    // A curator without a room: its playlists.
                    let body = self.get_request(&Request::get(&format!("/v1/catalog/{sf}/apple-curators/{id}/playlists"), &[]))?;
                    let items = match body {
                        Some(b) => shelves::items_page(&b)?.items,
                        None => Vec::new(),
                    };
                    let shelves = if items.is_empty() { Vec::new() } else { vec![Shelf { title: "Playlists".into(), items }] };
                    return Ok(Page { title: name, shelves, ..Page::default() });
                };
                let body = self.get_request(&Request::get(&format!("/v1/editorial/{sf}/groupings/{grouping}"), &web))?;
                let mut page = editorial_page(&body.ok_or_else(|| anyhow!("Apple Music has no page for this category"))?)?;
                if page.title.is_empty() {
                    page.title = name;
                }
                return Ok(page);
            }
            "grouping" => format!("/v1/editorial/{sf}/groupings/{id}"),
            "multiroom" => format!("/v1/editorial/{sf}/multirooms/{id}"),
            "room" => format!("/v1/editorial/{sf}/rooms/{id}"),
            _ => bail!("there is no room called {}", clip(room, 40)),
        };
        let body = self.get_request(&Request::get(&path, &web))?.ok_or_else(|| anyhow!("Apple Music has no such page"))?;
        editorial_page(&body)
    }

    /// Top Picks for You (the first shelf of the web app's Home), or None when Apple sends none.
    pub fn top_picks(&self) -> Result<Option<Shelf>> {
        match self.get_request(&listen_now_request(&utc_offset()))? {
            Some(body) => top_picks(&body),
            None => Ok(None),
        }
    }

    /// Favourites a catalogue artist (`on`), or removes them from Favourites.
    pub fn favourite_artist(&self, artist_id: &str, on: bool) -> Result<()> {
        let req = favourite_artist_request(artist_id, on)?;
        let (status, body) = self.request(&req)?;
        match status {
            // Removing an artist who was not a Favourite is done too.
            404 if !on => Ok(()),
            _ => crate::requests::check_write(&req, status, &body),
        }
    }

    /// A GET built as a [`Request`]: the body on 200, None on 204 and 404.
    fn get_request(&self, req: &Request) -> Result<Option<String>> {
        let query: Vec<(&str, &str)> = req.query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.get_opt(&req.path, &query)
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
