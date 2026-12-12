//! Pure mapping of the browsing answers (Home, New, Radio, Charts, artist and album pages,
//! library lists, stations, ratings, credits) into the [`crate::browse`] types.
//!
//! No network here: every function takes a response body, so the tests run on synthetic
//! fixtures. Odd shapes (a missing field, a null, a number where a list was expected, an item
//! of a kind prestissimo cannot show) give empty or partial results, never a panic; only a body
//! that is not JSON, or an artist or album answer with no artist or album in it, is an error.

use crate::browse::{Credit, Item, Page, Rating, Shelf, Station};
use crate::models::{Album, Playlist, Song};
use crate::wire::{self, AlbumAttrs, ArtistAttrs, PlaylistAttrs, Res, SongAttrs};
use anyhow::{anyhow, Context, Result};
use serde_json::Value;

/// Deepest nesting of editorial elements or recommendation groups that is followed.
const MAX_DEPTH: usize = 8;

/// The artist views asked for, in the web app's order (Apple's `meta.views.order` wins when
/// it is there). `playlists` repeats `featured-playlists` and videos cannot play: not asked.
pub(crate) const ARTIST_VIEWS: &[&str] = &[
    "latest-release",
    "top-songs",
    "featured-albums",
    "full-albums",
    "featured-playlists",
    "singles",
    "live-albums",
    "compilation-albums",
    "appears-on-albums",
    "more-to-hear",
    "radio-shows",
    "similar-artists",
];

/// The album views asked for: Other Versions, More by the artist, Featured On, You Might Also Like.
pub(crate) const ALBUM_VIEWS: &[&str] = &["other-versions", "more-by-artist", "appears-on", "you-might-also-like"];

// ---- small readers -----------------------------------------------------------------------------

/// A non-empty string (a number as its decimal text), else None.
fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// A title: a string, or an object with `stringForDisplay`.
fn display(v: Option<&Value>) -> Option<String> {
    let v = v?;
    text(Some(v)).or_else(|| text(v.get("stringForDisplay")))
}

/// The title of a recommendation group or an editorial element (`title`, else `name`).
fn title_of(el: &Value) -> Option<String> {
    let a = el.get("attributes")?;
    display(a.get("title")).or_else(|| display(a.get("name")))
}

fn parse(body: &str, what: &str) -> Result<Value> {
    serde_json::from_str(body).with_context(|| format!("{what}: response is not JSON"))
}

/// The array at `pointer`, taken out of `v`; empty when it is missing or not an array.
fn take_array(v: &mut Value, pointer: &str) -> Vec<Value> {
    match v.pointer_mut(pointer).map(Value::take) {
        Some(Value::Array(a)) => a,
        _ => Vec::new(),
    }
}

/// The resources at `pointer` as shelf items (see [`item`]).
fn items_at(v: &mut Value, pointer: &str) -> Vec<Item> {
    take_array(v, pointer).into_iter().filter_map(item).collect()
}

/// `top-songs` -> `Top Songs`.
fn slug_title(slug: &str) -> String {
    let words = slug.split(['-', '_']).filter(|w| !w.is_empty()).map(|w| {
        let mut c = w.chars();
        c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
    });
    words.collect::<Vec<_>>().join(" ")
}

/// `PERFORMING ARTISTS` -> `Performing Artists`; text with any lower-case letter is kept.
fn calm_caps(s: &str) -> String {
    if s.chars().any(char::is_lowercase) {
        return s.to_string();
    }
    let words = s.split(' ').map(|w| {
        let mut c = w.chars();
        c.next().map(|f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect::<String>()).unwrap_or_default()
    });
    words.collect::<Vec<_>>().join(" ")
}

// ---- items -------------------------------------------------------------------------------------

/// One resource as a shelf item. Music videos, curators, editorial links and other kinds
/// prestissimo cannot show are skipped, as are albums, playlists and artists with no id at all
/// (nothing could open them). A catalogue song that cannot be played in this storefront is
/// kept without a catalogue id, the way every other song list keeps it.
pub(crate) fn item(v: Value) -> Option<Item> {
    enum K {
        Song,
        Album,
        Playlist,
        Artist,
        Station,
    }
    let k = match v.get("type").and_then(Value::as_str)? {
        "songs" | "library-songs" => K::Song,
        "albums" | "library-albums" => K::Album,
        "playlists" | "library-playlists" => K::Playlist,
        "artists" | "library-artists" => K::Artist,
        "stations" => K::Station,
        // A radio show (see crate::radio); curators of other kinds are skipped.
        "apple-curators" => return crate::radio::show(&v).map(Item::Show),
        _ => return None,
    };
    match k {
        K::Song => serde_json::from_value::<Res<SongAttrs>>(v)
            .ok()
            .and_then(wire::song)
            .filter(|s| s.catalog_id.is_some() || s.library_id.is_some() || !s.name.is_empty())
            .map(Item::Song),
        K::Album => serde_json::from_value::<Res<AlbumAttrs>>(v)
            .ok()
            .and_then(wire::album)
            .filter(|a| a.catalog_id.is_some() || a.library_id.is_some())
            .map(Item::Album),
        K::Playlist => serde_json::from_value::<Res<PlaylistAttrs>>(v)
            .ok()
            .and_then(wire::playlist)
            .filter(|p| p.catalog_id.is_some() || p.library_id.is_some())
            .map(Item::Playlist),
        K::Artist => serde_json::from_value::<Res<ArtistAttrs>>(v)
            .ok()
            .and_then(wire::artist)
            .filter(|a| a.catalog_id.is_some() || a.library_id.is_some())
            .map(Item::Artist),
        // A radio show's episode is a show item (it plays on its own); any other a station.
        K::Station => crate::radio::episode(&v).map(Item::Show).or_else(|| station(&v).map(Item::Station)),
    }
}

/// A `stations` resource. `live` is a broadcast (`isLive`) or any other stream that is not a
/// run of songs (a radio show episode, `playParams.format` `stream`); algorithmic stations
/// (`format` `tracks`) play through `station_next_tracks`. The subtitle is the station's
/// tagline or short note (or its provider), with "Live" in front for a live broadcast.
pub(crate) fn station(v: &Value) -> Option<Station> {
    if v.get("type").and_then(Value::as_str) != Some("stations") {
        return None;
    }
    let id = text(v.get("id"))?;
    let null = Value::Null;
    let a = v.get("attributes").unwrap_or(&null);
    let on_air = a.get("isLive").and_then(Value::as_bool).unwrap_or(false);
    let stream = a.pointer("/playParams/format").and_then(Value::as_str) == Some("stream");
    let notes = a.get("editorialNotes");
    let line = [notes.and_then(|n| n.get("tagline")), notes.and_then(|n| n.get("short")), a.get("stationProviderName")]
        .into_iter()
        .find_map(text)
        .map(|s| plain_text(&s))
        .filter(|s| !s.is_empty());
    let subtitle = match (on_air, line) {
        (true, Some(l)) => format!("Live \u{b7} {l}"),
        (true, None) => "Live".to_string(),
        (false, l) => l.unwrap_or_default(),
    };
    Some(Station {
        id,
        name: text(a.get("name")).unwrap_or_default(),
        subtitle,
        live: on_air || stream,
        artwork: a.pointer("/artwork/url").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_string),
    })
}

/// A shelf title for items that came without one (an editorial carousel).
fn untitled(items: &[Item]) -> String {
    if !items.is_empty() && items.iter().all(|i| matches!(i, Item::Station(s) if s.live)) {
        "Live Radio".into()
    } else {
        "Featured".into()
    }
}

// ---- notes -------------------------------------------------------------------------------------

/// Apple's editorial HTML as plain text: tags dropped (`<br>` and paragraph ends become line
/// breaks), the common entities decoded, runs of blank lines folded to one, ends trimmed. A `<`
/// that does not open a tag and an unknown `&...;` are kept as they are.
pub(crate) fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find(['<', '&']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if tail.starts_with('<') {
            let opens_tag = tail[1..].chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '/' || c == '!');
            match tail.find('>') {
                Some(end) if opens_tag => {
                    let tag = tail[1..end].trim().trim_end_matches('/').to_ascii_lowercase();
                    match tag.split_whitespace().next().unwrap_or("") {
                        "br" | "/p" | "/div" | "/li" | "/h1" | "/h2" | "/h3" => out.push('\n'),
                        "p" | "div" | "li" if !out.is_empty() && !out.ends_with('\n') => out.push('\n'),
                        _ => {}
                    }
                    rest = &tail[end + 1..];
                }
                _ => {
                    out.push('<');
                    rest = &tail[1..];
                }
            }
        } else {
            let end = tail[1..].find(';').map(|e| e + 1).filter(|&e| e <= 10);
            match end.and_then(|e| entity(&tail[1..e]).map(|c| (e, c))) {
                Some((e, c)) => {
                    out.push(c);
                    rest = &tail[e + 1..];
                }
                None => {
                    out.push('&');
                    rest = &tail[1..];
                }
            }
        }
    }
    out.push_str(rest);
    tidy(&out)
}

fn entity(name: &str) -> Option<char> {
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        _ => {
            let n = name.strip_prefix('#')?;
            let code = match n.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => n.parse().ok()?,
            };
            char::from_u32(code).filter(|c| !c.is_control() || *c == '\n')?
        }
    };
    Some(c)
}

/// Trailing spaces off every line, at most one blank line in a row, the ends trimmed.
fn tidy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = false;
    for line in s.lines().map(str::trim_end) {
        if line.trim().is_empty() {
            blank = !out.is_empty();
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
            if blank {
                out.push('\n');
            }
        }
        blank = false;
        out.push_str(line);
    }
    let lead = out.len() - out.trim_start().len();
    out.drain(..lead);
    out
}

/// An item's notes as plain text: `editorialNotes.standard`, else `.short`, else an artist's
/// `artistBio`; empty when it has none.
fn notes_of(attributes: Option<&Value>) -> String {
    let notes = attributes.and_then(|a| a.get("editorialNotes"));
    [notes.and_then(|n| n.get("standard")), notes.and_then(|n| n.get("short")), attributes.and_then(|a| a.get("artistBio"))]
        .into_iter()
        .find_map(text)
        .map(|s| plain_text(&s))
        .unwrap_or_default()
}

// ---- Home --------------------------------------------------------------------------------------

/// The shelves of `/v1/me/recommendations` in Apple's order (a group's nested groups follow it
/// as shelves of their own, untitled ones under the group's title) and the index of the
/// Recently Played shelf, if there is one. Empty groups are dropped.
pub(crate) fn recommendations(body: &str) -> Result<(Vec<Shelf>, Option<usize>)> {
    let mut v = parse(body, "recommendations")?;
    let mut shelves = Vec::new();
    let mut recent = None;
    for mut g in take_array(&mut v, "/data") {
        group_shelves(&mut g, "", 0, &mut shelves, &mut recent);
    }
    Ok((shelves, recent))
}

fn group_shelves(g: &mut Value, parent: &str, depth: usize, out: &mut Vec<Shelf>, recent: &mut Option<usize>) {
    if depth > MAX_DEPTH {
        return;
    }
    let title = title_of(g).unwrap_or_else(|| parent.to_string());
    let is_recent = g.pointer("/attributes/kind").and_then(Value::as_str) == Some("recently-played")
        || title.eq_ignore_ascii_case("recently played");
    let items = items_at(g, "/relationships/contents/data");
    if !items.is_empty() {
        if is_recent && recent.is_none() {
            *recent = Some(out.len());
        }
        out.push(Shelf { title: title.clone(), items });
    }
    for mut nested in take_array(g, "/relationships/recommendations/data") {
        group_shelves(&mut nested, &title, depth + 1, out, recent);
    }
}

/// Home: the recommendation shelves, with Recently Played (from its own endpoint) after the
/// first shelf when the recommendations had none, and Heavy Rotation after Recently Played
/// unless a shelf of that name is already there.
pub(crate) fn home(mut shelves: Vec<Shelf>, recent_at: Option<usize>, recent: Vec<Item>, heavy: Vec<Item>) -> Page {
    let mut after = recent_at.filter(|&i| i < shelves.len());
    if after.is_none() && !recent.is_empty() {
        let at = shelves.len().min(1);
        shelves.insert(at, Shelf { title: "Recently Played".into(), items: recent });
        after = Some(at);
    }
    let has_heavy = shelves.iter().any(|s| s.title.eq_ignore_ascii_case("heavy rotation"));
    if !heavy.is_empty() && !has_heavy {
        let at = after.map_or(shelves.len().min(1), |i| i + 1);
        shelves.insert(at, Shelf { title: "Heavy Rotation".into(), items: heavy });
    }
    Page { title: "Home".into(), subtitle: String::new(), notes: String::new(), shelves }
}

// ---- New and Radio (editorial groupings) -------------------------------------------------------

/// The shelves of an editorial grouping (`/v1/editorial/{sf}/groupings?platform=web&name=...`).
///
/// The grouping holds tabs (Radio has one per audience: the "Subscriber" tab is used, else the
/// first); a tab holds editorial elements. An element with `contents` is a shelf under its
/// `name` or `title`. An element with titled children is a section: each child is read the same
/// way. An element whose children have no titles is a carousel of cards (the featured banner,
/// On Air Now): its cards' contents make one shelf, under the element's title or "Featured".
pub(crate) fn editorial_shelves(body: &str) -> Result<Vec<Shelf>> {
    let mut v = parse(body, "editorial grouping")?;
    let mut out = Vec::new();
    let mut groupings = take_array(&mut v, "/data");
    let Some(grouping) = groupings.first_mut() else { return Ok(out) };
    let mut tabs = take_array(grouping, "/relationships/tabs/data");
    let pick = tabs.iter().position(|t| title_of(t).is_some_and(|n| n.eq_ignore_ascii_case("subscriber"))).unwrap_or(0);
    match tabs.get_mut(pick) {
        Some(tab) => element_shelves(tab, 0, &mut out),
        None => element_shelves(grouping, 0, &mut out),
    }
    Ok(out)
}

fn element_shelves(el: &mut Value, depth: usize, out: &mut Vec<Shelf>) {
    if depth > MAX_DEPTH {
        return;
    }
    let title = title_of(el);
    let items = items_at(el, "/relationships/contents/data");
    if !items.is_empty() {
        out.push(Shelf { title: title.clone().unwrap_or_else(|| untitled(&items)), items });
    }
    let mut children = take_array(el, "/relationships/children/data");
    if children.iter().any(|c| title_of(c).is_some()) {
        for c in &mut children {
            element_shelves(c, depth + 1, out);
        }
    } else {
        let mut items = Vec::new();
        for c in &mut children {
            card_items(c, depth + 1, &mut items);
        }
        if !items.is_empty() {
            out.push(Shelf { title: title.unwrap_or_else(|| untitled(&items)), items });
        }
    }
}

fn card_items(el: &mut Value, depth: usize, out: &mut Vec<Item>) {
    if depth > MAX_DEPTH {
        return;
    }
    out.extend(items_at(el, "/relationships/contents/data"));
    for mut c in take_array(el, "/relationships/children/data") {
        card_items(&mut c, depth + 1, out);
    }
}

/// The stations of a plain station list (`/v1/catalog/{sf}/stations?filter[...]`, a station
/// relationship), in order.
pub(crate) fn stations(body: &str) -> Result<Vec<Station>> {
    let v = parse(body, "stations")?;
    let data = v.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    Ok(data.iter().filter_map(station).collect())
}

/// The algorithmic stations recommended on Home (every shelf but Recently Played, which is
/// history, not a suggestion), without repeats.
pub(crate) fn recommended_stations(shelves: &[Shelf], recent_at: Option<usize>) -> Vec<Station> {
    let mut out: Vec<Station> = Vec::new();
    for (i, shelf) in shelves.iter().enumerate() {
        if Some(i) == recent_at {
            continue;
        }
        for it in &shelf.items {
            if let Item::Station(s) = it {
                if !s.live && !out.iter().any(|o| o.id == s.id) {
                    out.push(s.clone());
                }
            }
        }
    }
    out
}

/// Radio: the editorial shelves in Apple's order with "Stations for You" (the personal station
/// first, then the recommended ones) after the first shelf, and the live stations in front as
/// "Live Radio" when the editorial shelves hold no live station at all (the grouping failed or
/// changed shape).
pub(crate) fn radio(mut shelves: Vec<Shelf>, personal: Vec<Station>, recommended: Vec<Station>, live: Vec<Station>) -> Page {
    let mut for_you: Vec<Station> = Vec::new();
    for s in personal.into_iter().chain(recommended) {
        if !for_you.iter().any(|o| o.id == s.id) {
            for_you.push(s);
        }
    }
    if !has_live(&shelves) && !live.is_empty() {
        shelves.insert(0, Shelf { title: "Live Radio".into(), items: live.into_iter().map(Item::Station).collect() });
    }
    if !for_you.is_empty() {
        let at = shelves.len().min(1);
        shelves.insert(at, Shelf { title: "Stations for You".into(), items: for_you.into_iter().map(Item::Station).collect() });
    }
    Page { title: "Radio".into(), subtitle: String::new(), notes: String::new(), shelves }
}

/// Whether any shelf holds a live station.
pub(crate) fn has_live(shelves: &[Shelf]) -> bool {
    shelves.iter().flat_map(|s| &s.items).any(|i| matches!(i, Item::Station(s) if s.live))
}

// ---- Charts ------------------------------------------------------------------------------------

/// Charts (`/v1/catalog/{sf}/charts?types=songs,albums,playlists&with=dailyGlobalTopCharts,cityCharts`):
/// one shelf per chart, in `meta.results.order` (`most-played:songs`, ...), then any chart the
/// order left out (songs, albums, playlists, daily, city, then the rest).
pub(crate) fn charts(body: &str) -> Result<Page> {
    let mut v = parse(body, "charts")?;
    let order: Vec<(String, String)> = v
        .pointer("/meta/results/order")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).filter_map(|s| s.split_once(':')).map(|(c, k)| (c.to_string(), k.to_string())).collect())
        .unwrap_or_default();
    let mut results = match v.get_mut("results").map(Value::take) {
        Some(Value::Object(m)) => m,
        _ => Default::default(),
    };
    const KEYS: [&str; 5] = ["songs", "albums", "playlists", "dailyGlobalTopCharts", "cityCharts"];
    let mut keys: Vec<String> = KEYS.iter().map(|k| k.to_string()).collect();
    keys.extend(results.keys().filter(|k| !KEYS.contains(&k.as_str())).cloned());
    // Every chart as (key, chart id, chart object), in the fallback order.
    let mut pool: Vec<(String, String, Option<Value>)> = Vec::new();
    for key in keys {
        let Some(Value::Array(list)) = results.remove(&key) else { continue };
        for chart in list {
            let id = text(chart.get("chart")).unwrap_or_default();
            pool.push((key.clone(), id, Some(chart)));
        }
    }
    let mut picked: Vec<(String, Value)> = Vec::new();
    for (chart, key) in &order {
        if let Some(slot) = pool.iter_mut().find(|(k, c, v)| k == key && c == chart && v.is_some()) {
            picked.push((slot.0.clone(), slot.2.take().unwrap_or_default()));
        }
    }
    picked.extend(pool.into_iter().filter_map(|(k, _, v)| Some((k, v?))));
    let mut shelves = Vec::new();
    for (key, mut chart) in picked {
        let items = items_at(&mut chart, "/data");
        if items.is_empty() {
            continue;
        }
        let title = text(chart.get("name")).unwrap_or_else(|| match key.as_str() {
            "songs" => "Top Songs".into(),
            "albums" => "Top Albums".into(),
            "playlists" => "Top Playlists".into(),
            "dailyGlobalTopCharts" => "Daily Top 100".into(),
            "cityCharts" => "City Charts".into(),
            other => slug_title(other),
        });
        shelves.push(Shelf { title, items });
    }
    Ok(Page { title: "Charts".into(), subtitle: String::new(), notes: String::new(), shelves })
}

// ---- artist and album pages --------------------------------------------------------------------

/// The views of a resource fetched with `views=...` (`data[0].views.<name>`), as shelves: in
/// `meta.views.order`, then in `wanted` order, then any other view. A view's title is its
/// `attributes.title`, else its name in words. Empty views (and views of videos only) are
/// dropped, and so is a view that repeats an earlier one exactly.
fn view_shelves(d: &mut Value, wanted: &[&str]) -> Vec<Shelf> {
    let order: Vec<String> = d
        .pointer("/meta/views/order")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let mut views = match d.get_mut("views").map(Value::take) {
        Some(Value::Object(m)) => m,
        _ => return Vec::new(),
    };
    let mut names: Vec<String> = Vec::new();
    let candidates = order.into_iter().chain(wanted.iter().map(|w| w.to_string())).chain(views.keys().cloned().collect::<Vec<_>>());
    for name in candidates {
        if views.contains_key(&name) && !names.contains(&name) {
            names.push(name);
        }
    }
    let mut out: Vec<Shelf> = Vec::new();
    for name in names {
        let Some(mut view) = views.remove(&name) else { continue };
        let items = items_at(&mut view, "/data");
        if items.is_empty() {
            continue;
        }
        let title = display(view.pointer("/attributes/title")).unwrap_or_else(|| slug_title(&name));
        let shelf = Shelf { title, items };
        if !out.contains(&shelf) {
            out.push(shelf);
        }
    }
    out
}

/// An artist's page from `/v1/catalog/{sf}/artists/{id}?views=...&extend=editorialNotes,artistBio`:
/// the name, the first genre, the editorial notes (or the biography) and a shelf per view.
pub(crate) fn artist_page(body: &str) -> Result<Page> {
    let mut v = parse(body, "artist")?;
    let mut data = take_array(&mut v, "/data");
    let d = data.first_mut().filter(|d| d.is_object()).ok_or_else(|| anyhow!("no artist in the answer"))?;
    let shelves = view_shelves(d, ARTIST_VIEWS);
    let a = d.get("attributes");
    let title = text(a.and_then(|a| a.get("name"))).unwrap_or_default();
    let subtitle = text(a.and_then(|a| a.pointer("/genreNames/0"))).unwrap_or_default();
    let notes = notes_of(a);
    Ok(Page { title, subtitle, notes, shelves })
}

/// What `/v1/catalog/{sf}/albums/{id}?views=...&extend=editorialNotes` says about an album.
#[derive(Debug)]
pub(crate) struct AlbumAnswer {
    pub album: Album,
    /// The songs of the album in order (music videos skipped).
    pub tracks: Vec<Song>,
    /// The track list goes on past what came with the album (a `next` link): read it whole.
    pub more_tracks: bool,
    /// The album's name, "artist · year", its notes and a shelf per view.
    pub page: Page,
}

pub(crate) fn album_page(body: &str) -> Result<AlbumAnswer> {
    let mut v = parse(body, "album")?;
    let mut data = take_array(&mut v, "/data");
    let d = data.first_mut().filter(|d| d.is_object()).ok_or_else(|| anyhow!("no album in the answer"))?;
    let shelves = view_shelves(d, ALBUM_VIEWS);
    let more_tracks = d.pointer("/relationships/tracks/next").and_then(Value::as_str).is_some();
    let tracks = take_array(d, "/relationships/tracks/data");
    let tracks: Vec<Song> = wire::items_from_value::<SongAttrs>(Some(Value::Array(tracks))).into_iter().filter_map(wire::song).collect();
    let notes = notes_of(d.get("attributes"));
    let album = serde_json::from_value::<Res<AlbumAttrs>>(d.take())
        .ok()
        .and_then(wire::album)
        .ok_or_else(|| anyhow!("no album in the answer"))?;
    let year = album.year.map(|y| y.to_string());
    let subtitle = [Some(album.artist.clone()).filter(|a| !a.is_empty()), year].into_iter().flatten().collect::<Vec<_>>().join(" \u{b7} ");
    let page = Page { title: album.name.clone(), subtitle, notes, shelves };
    Ok(AlbumAnswer { album, tracks, more_tracks, page })
}

// ---- lists ---------------------------------------------------------------------------------------

/// One page of a plain resource list (Recently Played, Heavy Rotation, Recently Added).
#[derive(Debug)]
pub(crate) struct Items {
    pub items: Vec<Item>,
    /// Resources on the page before mapping (0 only when the page itself was empty).
    pub raw: usize,
    /// The `offset` of the next page.
    pub next: Option<usize>,
}

pub(crate) fn items_page(body: &str) -> Result<Items> {
    let mut v = parse(body, "list")?;
    let next = v.get("next").and_then(Value::as_str).and_then(wire::offset_param);
    let data = take_array(&mut v, "/data");
    let raw = data.len();
    Ok(Items { items: data.into_iter().filter_map(item).collect(), raw, next })
}

/// Made for You: the library's made-for-you playlists, then the personal mixes Home suggests
/// (playlists on a "Made for You" shelf, or with a personal mix id, `pl.pm-`), without repeats.
pub(crate) fn made_for_you(library: Vec<Playlist>, home: &[Shelf]) -> Vec<Playlist> {
    let mut out = library;
    for shelf in home {
        let mfy = shelf.title.to_lowercase().contains("made for you");
        for it in &shelf.items {
            let Item::Playlist(p) = it else { continue };
            let mix = p.catalog_id.as_deref().is_some_and(|id| id.starts_with("pl.pm-"));
            if (mfy || mix) && !out.iter().any(|q| same_playlist(q, p)) {
                out.push(p.clone());
            }
        }
    }
    out
}

fn same_playlist(a: &Playlist, b: &Playlist) -> bool {
    (a.catalog_id.is_some() && a.catalog_id == b.catalog_id)
        || (a.library_id.is_some() && a.library_id == b.library_id)
        || (!a.name.is_empty() && a.name.eq_ignore_ascii_case(&b.name))
}

/// Library artists sorted by name, ignoring case (stable: equal names keep Apple's order).
pub(crate) fn sort_artists(artists: &mut [crate::models::Artist]) {
    artists.sort_by_cached_key(|a| a.name.to_lowercase());
}

// ---- stations, ratings, credits, links -----------------------------------------------------------

/// The first station in an answer: a station relationship (`songs/{id}/station`), or a song or
/// artist carrying it (`?include=station`).
pub(crate) fn first_station(body: &str) -> Result<Option<Station>> {
    let v = parse(body, "station")?;
    let data = v.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    Ok(data.iter().find_map(|d| {
        station(d).or_else(|| d.pointer("/relationships/station/data").and_then(Value::as_array).and_then(|a| a.iter().find_map(station)))
    }))
}

/// The id of the first resource of type `kind` in `data` (an album's artists, a library song's
/// catalogue song).
pub(crate) fn first_id(body: &str, kind: &str) -> Result<Option<String>> {
    let v = parse(body, kind)?;
    let data = v.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    Ok(data.iter().filter(|d| d.get("type").and_then(Value::as_str) == Some(kind)).find_map(|d| text(d.get("id"))))
}

/// The rating in `/v1/me/ratings/songs?ids=...`: a positive value is Favourite, a negative one
/// Suggest Less; no rating (an empty list) or anything else is none.
pub(crate) fn rating(body: &str) -> Result<Rating> {
    let v = parse(body, "rating")?;
    let value = match v.pointer("/data/0/attributes/value") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    Ok(match value {
        Some(x) if x > 0.0 => Rating::Love,
        Some(x) if x < 0.0 => Rating::Dislike,
        _ => Rating::None,
    })
}

/// A song's credits from `/v1/catalog/{sf}/songs/{id}/credits`: role categories (Performing
/// Artists, Composition & Lyrics, Production & Engineering) of credited people, each with role
/// names. One [`Credit`] per role in order of first mention, with everyone credited with it;
/// a person with no role names is credited under the category's title.
pub(crate) fn credits(body: &str) -> Result<Vec<Credit>> {
    let mut v = parse(body, "credits")?;
    let mut out: Vec<Credit> = Vec::new();
    for mut category in take_array(&mut v, "/data") {
        let fallback = title_of(&category).map(|t| calm_caps(&t)).unwrap_or_else(|| "Credits".into());
        for person in take_array(&mut category, "/relationships/credit-artists/data") {
            let Some(name) = text(person.pointer("/attributes/name")) else { continue };
            let mut roles: Vec<String> = person
                .pointer("/attributes/roleNames")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|r| text(Some(r))).collect())
                .unwrap_or_default();
            if roles.is_empty() {
                roles.push(fallback.clone());
            }
            for role in roles {
                match out.iter_mut().find(|c| c.role == role) {
                    Some(c) if c.names.contains(&name) => {}
                    Some(c) => c.names.push(name.clone()),
                    None => out.push(Credit { role, names: vec![name.clone()] }),
                }
            }
        }
    }
    Ok(out)
}

/// The catalogue ids of a song's first artist and its album, from `/v1/catalog/{sf}/songs/{id}`
/// (the `artists` and `albums` relationships come with a song).
pub(crate) fn song_links(body: &str) -> Result<(Option<String>, Option<String>)> {
    let v = parse(body, "song")?;
    let first = |rel: &str, kind: &str| {
        v.pointer(&format!("/data/0/relationships/{rel}/data"))
            .and_then(Value::as_array)
            .and_then(|a| {
                a.iter()
                    .filter(|x| x.get("type").and_then(Value::as_str).is_none_or(|t| t == kind))
                    .find_map(|x| text(x.get("id")))
            })
    };
    Ok((first("artists", "artists"), first("albums", "albums")))
}

/// The songs of a station's next tracks (`/v1/me/stations/next-tracks/{id}`), in order.
pub(crate) fn songs(body: &str) -> Result<Vec<Song>> {
    Ok(wire::songs_page(body).context("station tracks")?.items)
}

/// The playlist in the answer to creating one, if it names one.
pub(crate) fn created_playlist(body: &str) -> Option<Playlist> {
    wire::playlists_page(body).ok()?.items.into_iter().next()
}
