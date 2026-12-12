//! Pages and station songs from Apple Music, off the UI thread (PARITY UI track).
//!
//! The app hands each [`BrowseRequest`] to [`start`]'s sender (a channel send is all the UI
//! thread pays) and the answers come back through the [`Notifier`] as [`Update::Page`] and
//! [`Update::StationTracks`], which wake the UI loop. One thread does the work, asleep on its
//! channel until asked; requests that queued up behind a slow one are served in order, each
//! once.
//!
//! Pages are remembered for [`PAGE_LIFE`] (at most [`CACHE_PAGES`] of them), so going back to a
//! page is answered at once, without a request; a failure is never remembered (opening the page
//! again tries again), and [`BrowseRequest::Forget`] drops the library's pages after an action
//! changed the library. Station songs are never remembered: each answer is the station's next
//! songs.
//!
//! The Apple Music client is created on the first request, so a session that never opens a page
//! never touches the network from here; a client whose sign-in Apple refused is dropped, so the
//! next request reads the token again. What the worker asks of Apple is a [`Source`], so tests
//! use fakes.

use crate::app::pages::{
    album_line, BrowseRequest, ARTISTS, CHARTS, HOME, MADE_FOR_YOU, NEW, PAGE_LIFE, RADIO, RECENTLY_ADDED, STATION_FAILED, TRACKS,
};
use crate::inbox::{Notifier, Update};
use prestissimo_apple::browse::{Item, Page, Shelf};
use prestissimo_apple::{Album, Client, Song};
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// How many pages the worker remembers.
pub const CACHE_PAGES: usize = 24;
/// How many recently added albums and playlists the library's Recently Added lists.
pub const RECENTLY_ADDED_LIMIT: usize = 100;

/// What the worker asks Apple Music for.
pub trait Source: Send + 'static {
    /// The page for a key (see [`crate::App::open_page`]).
    fn page(&mut self, key: &str) -> anyhow::Result<Page>;
    /// The next songs of an algorithmic station.
    fn station_tracks(&mut self, station_id: &str) -> anyhow::Result<Vec<Song>>;
}

/// The real Apple Music: a [`Client`] created on the first request (and again on the next one
/// when creating it failed, offline say).
#[derive(Default)]
pub struct AppleSource {
    client: Option<Client>,
}

impl AppleSource {
    fn with_client<T>(&mut self, f: impl FnOnce(&Client) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let client = match self.client.take() {
            Some(c) => c,
            None => Client::new()?,
        };
        let answer = f(&client);
        // A refused sign-in drops the client: the next request reads the token again.
        let keep = match &answer {
            Ok(_) => true,
            Err(e) => {
                let why = crate::online::short_message(e);
                !why.contains("sign")
            }
        };
        if keep {
            self.client = Some(client);
        }
        answer
    }
}

impl Source for AppleSource {
    fn page(&mut self, key: &str) -> anyhow::Result<Page> {
        self.with_client(|c| fetch_page(c, key))
    }

    fn station_tracks(&mut self, station_id: &str) -> anyhow::Result<Vec<Song>> {
        self.with_client(|c| c.station_next_tracks(station_id))
    }
}

/// What a page key asks of Apple Music, as one page. An album's and a catalogue playlist's track
/// lists come as the page's first shelf ([`album_page`], [`playlist_page`]); the library's lists
/// as one-shelf pages ([`list_page`]).
pub fn fetch_page(client: &Client, key: &str) -> anyhow::Result<Page> {
    let key = key.trim();
    match key {
        HOME => client.home_page(),
        NEW => client.new_page(),
        RADIO => client.radio_page(),
        CHARTS => client.charts_page(),
        RECENTLY_ADDED => Ok(list_page("Recently Added", client.library_recently_added(RECENTLY_ADDED_LIMIT)?)),
        ARTISTS => Ok(list_page("Artists", client.library_artists()?.into_iter().map(Item::Artist).collect())),
        MADE_FOR_YOU => Ok(list_page("Made for You", client.made_for_you()?.into_iter().map(Item::Playlist).collect())),
        _ => {
            if let Some(id) = key.strip_prefix("artist:") {
                return client.artist_page(id.trim());
            }
            if let Some(id) = key.strip_prefix("album:") {
                let (album, songs, extras) = client.album_page(id.trim())?;
                return Ok(album_page(&album, songs, extras));
            }
            if let Some(id) = key.strip_prefix("playlist:") {
                return Ok(playlist_page(client.catalog_playlist_tracks(id.trim())?));
            }
            anyhow::bail!("there is no page called {key}")
        }
    }
}

/// A one-shelf page: a library list (Recently Added, Artists, Made for You).
pub fn list_page(title: &str, items: Vec<Item>) -> Page {
    Page { title: title.into(), shelves: vec![Shelf { title: title.into(), items }], ..Page::default() }
}

/// An album's page: its name, its artist and year (unless the extras say otherwise), the
/// extras' notes, its tracks as the first shelf, then the extras' shelves.
pub fn album_page(album: &Album, songs: Vec<Song>, extras: Page) -> Page {
    let subtitle = if extras.subtitle.trim().is_empty() { album_line(album) } else { extras.subtitle };
    let title = if album.name.trim().is_empty() { extras.title } else { album.name.clone() };
    let mut shelves = vec![Shelf { title: TRACKS.into(), items: songs.into_iter().map(Item::Song).collect() }];
    shelves.extend(extras.shelves);
    Page { title, subtitle, notes: extras.notes, shelves }
}

/// A catalogue playlist's page: its tracks as the only shelf (the app names it after the
/// playlist it was opened from).
pub fn playlist_page(songs: Vec<Song>) -> Page {
    Page { shelves: vec![Shelf { title: TRACKS.into(), items: songs.into_iter().map(Item::Song).collect() }], ..Page::default() }
}

/// Starts the worker; send it requests, answers arrive through `notifier`. Its thread ends when
/// the returned sender (and every clone of it) is dropped.
pub fn start(notifier: Notifier) -> Sender<BrowseRequest> {
    start_with(AppleSource::default(), notifier, PAGE_LIFE)
}

/// [`start`] with another source and page lifetime (tests).
pub fn start_with<S: Source>(source: S, notifier: Notifier, life: Duration) -> Sender<BrowseRequest> {
    let (requests, from_app) = mpsc::channel::<BrowseRequest>();
    std::thread::Builder::new().name("browse".into()).spawn(move || serve(from_app, source, notifier, life)).expect("spawning the browse thread");
    requests
}

/// The pages remembered: the oldest goes first when it is full; an entry lives `life` from when
/// it was fetched.
struct Cache {
    entries: VecDeque<(String, Instant, Page)>,
    life: Duration,
}

impl Cache {
    fn get(&mut self, key: &str, now: Instant) -> Option<Page> {
        let i = self.entries.iter().position(|(k, _, _)| k == key)?;
        if now.saturating_duration_since(self.entries[i].1) >= self.life {
            self.entries.remove(i);
            return None;
        }
        Some(self.entries[i].2.clone())
    }

    fn put(&mut self, key: String, page: Page, now: Instant) {
        if self.life.is_zero() {
            return;
        }
        self.entries.retain(|(k, _, _)| *k != key);
        while self.entries.len() >= CACHE_PAGES {
            self.entries.pop_front();
        }
        self.entries.push_back((key, now, page));
    }

    /// Drops the pages whose keys start with `prefix`.
    fn forget(&mut self, prefix: &str) {
        self.entries.retain(|(k, _, _)| !k.starts_with(prefix));
    }
}

/// The worker: asleep until asked. A source that panics answers with a failure, so the next
/// request is still served.
fn serve<S: Source>(from_app: Receiver<BrowseRequest>, mut source: S, notifier: Notifier, life: Duration) {
    let mut cache = Cache { entries: VecDeque::new(), life };
    while let Ok(first) = from_app.recv() {
        let mut jobs = vec![first];
        while let Ok(more) = from_app.try_recv() {
            if !jobs.contains(&more) {
                jobs.push(more);
            }
        }
        // Forgetting first: it only makes the pages served after it fresher, and a page asked
        // for both before and after it in this batch is served once (the batch has no repeats).
        for job in &jobs {
            if let BrowseRequest::Forget(prefix) = job {
                cache.forget(prefix);
            }
        }
        for job in jobs {
            match job {
                BrowseRequest::Forget(_) => {}
                BrowseRequest::Page(key) => {
                    let page = match cache.get(&key, Instant::now()) {
                        Some(page) => Ok(page),
                        None => match std::panic::catch_unwind(AssertUnwindSafe(|| source.page(&key))) {
                            Ok(Ok(page)) => {
                                cache.put(key.clone(), page.clone(), Instant::now());
                                Ok(page)
                            }
                            Ok(Err(e)) => Err(crate::online::short_message(&e)),
                            Err(_) => Err("Apple Music did not answer".to_string()),
                        },
                    };
                    notifier.send(Update::Page { key, page });
                }
                BrowseRequest::StationTracks(station_id) => {
                    let songs = match std::panic::catch_unwind(AssertUnwindSafe(|| source.station_tracks(&station_id))) {
                        Ok(Ok(songs)) => songs,
                        Ok(Err(e)) => {
                            // Why, ahead of the empty answer (which puts the station's name in).
                            notifier.send(Update::Status(format!("{STATION_FAILED}{}", crate::online::short_message(&e))));
                            Vec::new()
                        }
                        Err(_) => Vec::new(),
                    };
                    notifier.send(Update::StationTracks { station_id, songs });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::{inbox, Inbox};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Answers arrive on `inbox`; `next` waits for one (woken by the notifier, no polling).
    struct Answers {
        inbox: Inbox,
        woken: mpsc::Receiver<()>,
    }

    impl Answers {
        fn new() -> (Notifier, Answers) {
            let (n, inbox) = inbox();
            let (tx, woken) = mpsc::channel();
            inbox.set_waker(Arc::new(move || {
                let _ = tx.send(());
            }));
            (n, Answers { inbox, woken })
        }

        fn next(&self) -> Update {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(u) = self.inbox.try_recv() {
                    return u;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "no answer came");
                let _ = self.woken.recv_timeout(left);
            }
        }
    }

    /// A made-up Apple Music: pages named after their key, "fail:" keys fail, "panic:" keys
    /// panic; it counts its calls.
    struct Fake {
        calls: Arc<AtomicUsize>,
    }

    impl Source for Fake {
        fn page(&mut self, key: &str) -> anyhow::Result<Page> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if key.starts_with("fail:") {
                anyhow::bail!("GET /v1/me/x: HTTP 503: busy");
            }
            if key.starts_with("panic:") {
                panic!("a made-up crash");
            }
            Ok(Page { title: format!("Page {key}"), ..Page::default() })
        }

        fn station_tracks(&mut self, station_id: &str) -> anyhow::Result<Vec<Song>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if station_id == "dead" {
                anyhow::bail!("connection refused");
            }
            Ok((0..3).map(|i| Song { catalog_id: Some(format!("{station_id}.{i}")), ..Song::default() }).collect())
        }
    }

    fn page_answer(u: Update) -> (String, Result<String, String>) {
        match u {
            Update::Page { key, page } => (key, page.map(|p| p.title)),
            other => panic!("expected a page, got {other:?}"),
        }
    }

    #[test]
    fn pages_are_remembered_for_their_life_and_failures_are_not() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (n, answers) = Answers::new();
        let tx = start_with(Fake { calls: calls.clone() }, n, PAGE_LIFE);
        tx.send(BrowseRequest::Page("home".into())).unwrap();
        assert_eq!(page_answer(answers.next()), ("home".into(), Ok("Page home".into())));
        tx.send(BrowseRequest::Page("home".into())).unwrap();
        assert_eq!(page_answer(answers.next()), ("home".into(), Ok("Page home".into())));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the second answer came from memory");
        // A failure says why in a few words, and is asked again next time.
        for _ in 0..2 {
            tx.send(BrowseRequest::Page("fail:new".into())).unwrap();
            assert_eq!(page_answer(answers.next()), ("fail:new".into(), Err("Apple Music did not answer".into())));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        // A source that panics is an answer too, and the worker goes on.
        tx.send(BrowseRequest::Page("panic:radio".into())).unwrap();
        assert!(page_answer(answers.next()).1.is_err());
        tx.send(BrowseRequest::Page("artist:1".into())).unwrap();
        assert_eq!(page_answer(answers.next()).1, Ok("Page artist:1".into()));
    }

    #[test]
    fn an_expired_page_is_fetched_again_and_station_songs_never_come_from_memory() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (n, answers) = Answers::new();
        let tx = start_with(Fake { calls: calls.clone() }, n, Duration::ZERO);
        for _ in 0..2 {
            tx.send(BrowseRequest::Page("home".into())).unwrap();
            assert!(page_answer(answers.next()).1.is_ok());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        for _ in 0..2 {
            tx.send(BrowseRequest::StationTracks("ra.1".into())).unwrap();
            match answers.next() {
                Update::StationTracks { station_id, songs } => {
                    assert_eq!(station_id, "ra.1");
                    assert_eq!(songs.len(), 3);
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        // A failing station: a word on the status line, then no songs.
        tx.send(BrowseRequest::StationTracks("dead".into())).unwrap();
        assert!(matches!(answers.next(), Update::Status(s) if s == format!("{STATION_FAILED}offline")));
        assert!(matches!(answers.next(), Update::StationTracks { station_id, songs } if station_id == "dead" && songs.is_empty()));
    }

    #[test]
    fn forget_drops_the_librarys_pages_and_keeps_the_others() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (n, answers) = Answers::new();
        let tx = start_with(Fake { calls: calls.clone() }, n, PAGE_LIFE);
        for key in [ARTISTS, HOME, ARTISTS, HOME] {
            tx.send(BrowseRequest::Page(key.into())).unwrap();
            assert_eq!(page_answer(answers.next()).0, key);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "both remembered");
        // Forget is not answered; the library's page is fetched again, Home still remembered.
        tx.send(BrowseRequest::Forget(crate::app::pages::LIBRARY.into())).unwrap();
        for key in [ARTISTS, HOME] {
            tx.send(BrowseRequest::Page(key.into())).unwrap();
            assert_eq!(page_answer(answers.next()).0, key);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3, "only the library's page was fetched again");
        // Every page under the prefix goes, the rest stay.
        let mut c = Cache { entries: VecDeque::new(), life: PAGE_LIFE };
        let now = Instant::now();
        c.put(ARTISTS.into(), Page::default(), now);
        c.put(RECENTLY_ADDED.into(), Page::default(), now);
        c.put(HOME.into(), Page::default(), now);
        c.forget(crate::app::pages::LIBRARY);
        assert!(c.get(ARTISTS, now).is_none() && c.get(RECENTLY_ADDED, now).is_none() && c.get(HOME, now).is_some());
    }

    #[test]
    fn the_cache_keeps_the_newest_pages() {
        let mut c = Cache { entries: VecDeque::new(), life: PAGE_LIFE };
        let now = Instant::now();
        for i in 0..CACHE_PAGES + 3 {
            c.put(format!("k{i}"), Page::default(), now);
        }
        assert_eq!(c.entries.len(), CACHE_PAGES);
        assert!(c.get("k0", now).is_none());
        assert!(c.get(&format!("k{}", CACHE_PAGES + 2), now).is_some());
        assert!(c.get("k5", now + PAGE_LIFE).is_none(), "expired");
    }

    #[test]
    fn album_and_playlist_pages_carry_their_tracks_as_the_first_shelf() {
        let album = Album { name: "Made-Up Album".into(), artist: "Made-Up Band".into(), year: Some(2001), ..Album::default() };
        let songs: Vec<Song> = (0..2).map(|i| Song { name: format!("Song {i}"), ..Song::default() }).collect();
        let extras = Page { notes: "Notes.".into(), shelves: vec![Shelf { title: "More".into(), items: Vec::new() }], ..Page::default() };
        let p = album_page(&album, songs.clone(), extras);
        assert_eq!((p.title.as_str(), p.subtitle.as_str(), p.notes.as_str()), ("Made-Up Album", "Made-Up Band · 2001", "Notes."));
        assert_eq!(p.shelves.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), [TRACKS, "More"]);
        assert_eq!(p.shelves[0].items.len(), 2);
        let p = playlist_page(songs);
        assert_eq!(p.shelves.len(), 1);
        let p = list_page("Artists", Vec::new());
        assert_eq!((p.title.as_str(), p.shelves[0].title.as_str()), ("Artists", "Artists"));
    }
}
