//! Apple Music catalogue search off the UI thread.
//!
//! The search box hands every query change to [`start`]'s sender: a channel send is all the UI
//! thread pays, it never waits on the network and runs no timer for this. Three threads do the
//! rest, each asleep on its channel while nobody types:
//!
//! - the stamper notes when each query arrived and passes it on;
//! - the coordinator searches a query once it has rested for [`DEBOUNCE`] since it arrived (the
//!   latest query wins, so a burst of keys costs one search), answers from a small cache when it
//!   can, keeps at most one request in flight, and says "Apple Music did not answer" once a
//!   request has taken longer than [`PATIENCE`] (the answer still comes if it can);
//! - the fetcher makes that one request.
//!
//! One request answers a query with every kind at once (Top Results, songs, albums, artists,
//! playlists, stations and radio shows: [`Found`]). Answers go back as [`Update::CatalogResults`]
//! or [`Update::CatalogFailed`] through the [`Notifier`], which wakes the UI loop. An answer for a
//! query the user has typed past is not sent (the app would ignore it), but a good one is still
//! remembered.
//!
//! A second, smaller worker ([`start_albums`]) fetches the tracks of an Apple Music album the
//! user opened from search, answering with [`Update::CatalogAlbumTracks`]: one thread, asleep on
//! its channel until asked, the latest request winning over any queued behind the one in
//! flight.
//!
//! The Apple Music client is created on the first search that needs one, so a session that never
//! searches never touches the network from here. The searcher is a [`Searcher`] and the album
//! fetcher an [`AlbumFetcher`], so tests use fakes.

use crate::inbox::{Notifier, Update};
use prestissimo_apple::Song;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// A query is searched once it has not changed for this long.
pub const DEBOUNCE: Duration = Duration::from_millis(250);
/// How many queries the cache remembers.
pub const CACHE_QUERIES: usize = 64;
/// How long a remembered answer is reused.
pub const CACHE_TTL: Duration = Duration::from_secs(10 * 60);
/// Results of each kind asked for per search (the most the API gives per type).
pub const RESULT_LIMIT: u32 = 25;
/// How many albums' tracks the album worker remembers.
pub const ALBUM_CACHE: usize = 16;
/// Queries shorter than this many characters, after trimming, are never searched.
pub const MIN_QUERY_CHARS: usize = 2;
/// How long a request may take before the search view says Apple Music did not answer. The
/// HTTP client can take far longer to give up (a 30 s timeout, tried up to three times).
pub const PATIENCE: Duration = Duration::from_secs(8);

/// The short messages the search view shows in the Apple Music section's header.
const NOT_SIGNED_IN: &str = "not signed in to Apple Music";
const SIGN_IN_EXPIRED: &str = "Apple Music sign-in expired";
const OFFLINE: &str = "offline";
const NO_ANSWER: &str = "Apple Music did not answer";

/// What makes two queries the same search (the cache key, and how the app matches an answer to
/// its query): trimmed and lowercased.
pub fn query_key(query: &str) -> String {
    query.trim().to_lowercase()
}

/// Whether a query is long enough for a catalogue search.
pub fn searchable(query: &str) -> bool {
    query.trim().chars().nth(MIN_QUERY_CHARS - 1).is_some()
}

/// What Apple Music's catalogue answered for a search: every kind at once.
pub type Found = prestissimo_apple::search::SearchAnswer;

/// Searches Apple Music's catalogue: up to `limit` results of each kind for `term`, or a short
/// message saying why not ("offline", "Apple Music did not answer"), shown as is in the search
/// view.
pub trait Searcher: Send + 'static {
    fn search(&mut self, term: &str, limit: u32) -> Result<Found, String>;
}

/// A closure that finds songs only (tests).
impl<F> Searcher for F
where
    F: FnMut(&str, u32) -> Result<Vec<Song>, String> + Send + 'static,
{
    fn search(&mut self, term: &str, limit: u32) -> Result<Found, String> {
        self(term, limit).map(|songs| Found { songs, ..Found::default() })
    }
}

/// The real catalogue: an [`prestissimo_apple::Client`], created on the first search (and tried again on
/// the next search when creating it failed, say while offline). A client whose tokens Apple Music
/// refused is dropped, so the next search reads them again (the user may have saved a new one), and
/// so is one made before the sign-in changed (see [`crate::signin::Kept`]).
#[derive(Default)]
pub struct AppleSearcher {
    client: crate::signin::Kept<prestissimo_apple::Client>,
}

impl Searcher for AppleSearcher {
    fn search(&mut self, term: &str, limit: u32) -> Result<Found, String> {
        let (client, stamp) = self.client.take_or(|| prestissimo_apple::Client::new().map_err(|e| short_message(&e)))?;
        let answer = client.search_all(term, limit).map_err(|e| short_message(&e));
        if answer.as_ref().err().is_none_or(|message| keeps_client(message)) {
            self.client.keep(client, stamp);
        }
        answer
    }
}

/// Whether a client is kept after a search that ended with `message` (see [`short_message`]):
/// not when Apple Music refused its tokens, so the next search loads them again.
fn keeps_client(message: &str) -> bool {
    message != SIGN_IN_EXPIRED && message != NOT_SIGNED_IN
}

/// Words in an error that mean the network is not there (the transport errors of the HTTP
/// client: no DNS, no connection, a timeout). Only read when Apple Music gave no HTTP status.
const OFFLINE_SIGNS: [&str; 10] = [
    "io:",
    "timeout",
    "timed out",
    "host not found",
    "connection",
    "dns",
    "resolve",
    "network",
    "stalled",
    "disconnected",
];

/// A few words for the search view instead of the full error, which can be long. When Apple
/// Music answered with an HTTP status, the status alone decides (the body that follows it can
/// say anything); otherwise the error's words do.
pub fn short_message(e: &anyhow::Error) -> String {
    let text = format!("{e:#}").to_lowercase();
    let msg = match http_status(&text) {
        Some(401 | 403) => SIGN_IN_EXPIRED,
        Some(_) => NO_ANSWER,
        None if text.contains("user token") => NOT_SIGNED_IN,
        None if OFFLINE_SIGNS.iter().any(|s| text.contains(s)) => OFFLINE,
        None => NO_ANSWER,
    };
    msg.to_string()
}

/// The first HTTP status in a lowercased error ("get /v1/...: http 503: <body>"), if any: "http "
/// followed by exactly three digits.
fn http_status(text: &str) -> Option<u16> {
    text.match_indices("http ").find_map(|(i, m)| {
        let rest = &text[i + m.len()..];
        let digits = rest.get(..3).filter(|d| d.bytes().all(|b| b.is_ascii_digit()))?;
        if rest[3..].starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    })
}

/// The worker's timing and cache size ([`Tuning::default`] in the app; tests shorten them).
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    pub debounce: Duration,
    pub cache_queries: usize,
    pub cache_ttl: Duration,
    pub patience: Duration,
    /// Called when Apple refuses the sign-in (or there is none): opens Apple's sign-in window.
    /// None in tests, so a test never starts a real window.
    pub on_sign_in_needed: Option<fn(&Notifier)>,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning { debounce: DEBOUNCE, cache_queries: CACHE_QUERIES, cache_ttl: CACHE_TTL, patience: PATIENCE, on_sign_in_needed: None }
    }
}

/// Opens Apple's sign-in window from the background (quiet for a while after the user closed
/// one); the app hears how it ended.
fn sign_in_in_background(notifier: &Notifier) {
    let n = notifier.clone();
    crate::signin::request(crate::signin::Trigger::Background, move |f| n.send(Update::SignInFinished(f)));
}

/// Starts the catalogue search worker; send it queries, answers arrive through `notifier`.
/// Its threads end when the returned sender (and every clone of it) is dropped.
pub fn start(notifier: Notifier) -> Sender<String> {
    start_with(AppleSearcher::default(), notifier, Tuning { on_sign_in_needed: Some(sign_in_in_background), ..Tuning::default() })
}

/// [`start`] with another searcher and tuning (tests).
pub fn start_with<S: Searcher>(searcher: S, notifier: Notifier, tuning: Tuning) -> Sender<String> {
    let (queries, from_app) = mpsc::channel::<String>();
    let (events, inbox) = mpsc::channel::<Event>();
    let (jobs, to_fetch) = mpsc::channel::<String>();
    let answers = events.clone();
    spawn("catalog-fetch", move || fetch(to_fetch, searcher, answers));
    spawn("catalog-search", move || Coordinator::new(notifier, tuning, jobs).run(inbox));
    spawn("catalog-queries", move || stamp(from_app, events));
    queries
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("spawning a catalogue search thread");
}

/// What the coordinator hears.
enum Event {
    /// A query from the search box, and when it arrived.
    Query(String, Instant),
    /// The fetcher's answer for the query it was given.
    Answer(String, Result<Found, String>),
    /// The app dropped its sender.
    Closed,
}

/// The stamper: notes when each query arrived (whatever the coordinator is doing) and passes it
/// on; tells the coordinator to stop once the app has dropped its sender.
fn stamp(from_app: Receiver<String>, to: Sender<Event>) {
    for query in from_app {
        if to.send(Event::Query(query, Instant::now())).is_err() {
            return;
        }
    }
    let _ = to.send(Event::Closed);
}

/// The fetcher: one request at a time, as the coordinator hands them over. A searcher that panics
/// is an answer too ("Apple Music did not answer"), so the next query is still served.
fn fetch<S: Searcher>(jobs: Receiver<String>, mut searcher: S, answers: Sender<Event>) {
    for query in jobs {
        let answer = std::panic::catch_unwind(AssertUnwindSafe(|| searcher.search(query.trim(), RESULT_LIMIT)))
            .unwrap_or_else(|_| Err(NO_ANSWER.to_string()));
        if answers.send(Event::Answer(query, answer)).is_err() {
            return;
        }
    }
}

/// The request with the fetcher.
struct InFlight {
    query: String,
    key: String,
    since: Instant,
    /// The app has been told this query does not answer (it took longer than the patience, or
    /// waited behind a request that did), so no more is said until the answer comes.
    given_up: bool,
}

/// Decides what to search and when; never waits on the network.
struct Coordinator {
    notifier: Notifier,
    tuning: Tuning,
    cache: Cache<Found>,
    fetcher: Sender<String>,
    /// The key of the latest query from the app: answers for any other query are not sent.
    latest: String,
    /// The latest query while it rests, and when it arrived.
    resting: Option<(String, Instant)>,
    in_flight: Option<InFlight>,
    /// A rested query waiting for the request in flight to end (the latest wins), and whether
    /// the app has been told it does not answer.
    next: Option<(String, bool)>,
}

impl Coordinator {
    fn new(notifier: Notifier, tuning: Tuning, fetcher: Sender<String>) -> Self {
        Coordinator {
            notifier,
            tuning,
            cache: Cache::new(tuning.cache_queries, tuning.cache_ttl),
            fetcher,
            latest: String::new(),
            resting: None,
            in_flight: None,
            next: None,
        }
    }

    /// Asleep on the channel, waking for a message or for the next deadline: a resting query's
    /// debounce, or the patience of the request in flight. With neither (idle), no timer runs.
    fn run(mut self, inbox: Receiver<Event>) {
        loop {
            let first = match self.deadline() {
                None => inbox.recv().ok(),
                Some(at) => match inbox.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => {
                        self.on_time(Instant::now());
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => None,
                },
            };
            // Every sender gone (cannot happen before Closed, but never spin on it).
            let Some(first) = first else { return };
            // Everything already queued counts before any clock: the latest query wins.
            let mut event = Some(first);
            while let Some(e) = event {
                if !self.handle(e) {
                    return;
                }
                event = inbox.try_recv().ok();
            }
            self.on_time(Instant::now());
        }
    }

    /// False once the app has gone.
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Query(query, at) => {
                self.latest = query_key(&query);
                self.resting = Some((query, at));
            }
            Event::Answer(query, answer) => self.answered(query, answer),
            Event::Closed => return false,
        }
        true
    }

    fn deadline(&self) -> Option<Instant> {
        let rests = self.resting.as_ref().and_then(|(_, at)| at.checked_add(self.tuning.debounce));
        let patience = self.in_flight.as_ref().filter(|f| !f.given_up).and_then(|f| f.since.checked_add(self.tuning.patience));
        rests.into_iter().chain(patience).min()
    }

    /// Acts on the deadlines that have passed by `now`.
    fn on_time(&mut self, now: Instant) {
        let debounce = self.tuning.debounce;
        if self.resting.as_ref().is_some_and(|(_, at)| now.saturating_duration_since(*at) >= debounce) {
            if let Some((query, _)) = self.resting.take() {
                self.rested(query);
            }
        }
        let patience = self.tuning.patience;
        let overdue = match self.in_flight.as_mut() {
            Some(f) if !f.given_up && now.saturating_duration_since(f.since) >= patience => {
                f.given_up = true;
                true
            }
            _ => false,
        };
        if overdue {
            // The user waits on the query behind the request, or on the request's own.
            let waiting = match self.next.as_mut() {
                Some((query, told)) => {
                    *told = true;
                    Some(query.clone())
                }
                None => self.in_flight.as_ref().map(|f| f.query.clone()),
            };
            if let Some(query) = waiting {
                self.tell(query, Err(NO_ANSWER.to_string()));
            }
        }
    }

    /// The latest query has rested: answer it from the cache, ask the fetcher, or wait behind the
    /// request in flight.
    fn rested(&mut self, query: String) {
        if !searchable(&query) {
            // Nothing to search, and whatever waited behind the request in flight is out of date.
            self.next = None;
            return;
        }
        let key = query_key(&query);
        if let Some(found) = self.cache.get(&key, Instant::now()) {
            self.next = None;
            return self.tell(query, Ok(found));
        }
        let Some(f) = &self.in_flight else { return self.ask(query, key, false) };
        let (slow, same) = (f.given_up, f.key == key);
        if slow {
            // The request in flight is slow already: say so now. The answer still comes later.
            self.tell(query.clone(), Err(NO_ANSWER.to_string()));
        }
        // When the request in flight is this very query, its answer serves this one too.
        self.next = (!same).then_some((query, slow));
    }

    /// Hands a query to the fetcher (nothing else is in flight).
    fn ask(&mut self, query: String, key: String, told: bool) {
        match self.fetcher.send(query.clone()) {
            Ok(()) => self.in_flight = Some(InFlight { query, key, since: Instant::now(), given_up: told }),
            // The fetcher outlives every search (panics included), so this does not happen.
            Err(_) => self.tell(query, Err(NO_ANSWER.to_string())),
        }
    }

    /// The fetcher answered: remember a good answer, tell the app, then search what waited.
    fn answered(&mut self, query: String, answer: Result<Found, String>) {
        self.in_flight = None;
        if let Ok(found) = &answer {
            self.cache.put(query_key(&query), found.clone(), Instant::now());
        }
        // Failures are not remembered: the next search tries again.
        self.tell(query, answer);
        if let Some((query, told)) = self.next.take() {
            let key = query_key(&query);
            match self.cache.get(&key, Instant::now()) {
                Some(found) => self.tell(query, Ok(found)),
                None => self.ask(query, key, told),
            }
        }
    }

    /// Sends an answer to the app (all of it in one message), unless the user has typed past its
    /// query.
    fn tell(&self, query: String, answer: Result<Found, String>) {
        if query_key(&query) != self.latest {
            return;
        }
        if let (Err(message), Some(sign_in)) = (&answer, self.tuning.on_sign_in_needed) {
            if !keeps_client(message) {
                sign_in(&self.notifier);
            }
        }
        match answer {
            Ok(found) => self.notifier.send(Update::CatalogResults { query, found }),
            Err(message) => self.notifier.send(Update::CatalogFailed { query, message }),
        }
    }
}

/// The last few answers, newest last, each kept for `ttl` from when it was fetched.
struct Cache<T> {
    entries: VecDeque<(String, Instant, T)>,
    capacity: usize,
    ttl: Duration,
}

impl<T: Clone> Cache<T> {
    fn new(capacity: usize, ttl: Duration) -> Self {
        Cache { entries: VecDeque::with_capacity(capacity.min(CACHE_QUERIES)), capacity, ttl }
    }

    /// What is remembered for `key`, if fetched less than `ttl` ago (a hit counts as recent use).
    fn get(&mut self, key: &str, now: Instant) -> Option<T> {
        let i = self.entries.iter().position(|(k, _, _)| k == key)?;
        let entry = self.entries.remove(i)?;
        if now.saturating_duration_since(entry.1) >= self.ttl {
            return None;
        }
        let value = entry.2.clone();
        self.entries.push_back(entry);
        Some(value)
    }

    fn put(&mut self, key: String, value: T, now: Instant) {
        if self.capacity == 0 {
            return;
        }
        self.entries.retain(|(k, _, _)| *k != key);
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back((key, now, value));
    }
}

// ---- the tracks of Apple Music albums opened from search ----

/// Fetches the tracks of an Apple Music catalogue album (by its catalogue id) in album order, or
/// a short message saying why not.
pub trait AlbumFetcher: Send + 'static {
    fn tracks(&mut self, album_id: &str) -> Result<Vec<Song>, String>;
}

impl<F> AlbumFetcher for F
where
    F: FnMut(&str) -> Result<Vec<Song>, String> + Send + 'static,
{
    fn tracks(&mut self, album_id: &str) -> Result<Vec<Song>, String> {
        self(album_id)
    }
}

/// The real album fetcher: its own [`prestissimo_apple::Client`], created on the first album
/// opened, and dropped (to read the tokens again next time) when Apple Music refused them or the
/// sign-in changed, as [`AppleSearcher`] does.
#[derive(Default)]
pub struct AppleAlbums {
    client: crate::signin::Kept<prestissimo_apple::Client>,
}

impl AlbumFetcher for AppleAlbums {
    fn tracks(&mut self, album_id: &str) -> Result<Vec<Song>, String> {
        let (client, stamp) = self.client.take_or(|| prestissimo_apple::Client::new().map_err(|e| short_message(&e)))?;
        let answer = client.album_tracks(album_id).map_err(|e| short_message(&e));
        if answer.as_ref().err().is_none_or(|message| keeps_client(message)) {
            self.client.keep(client, stamp);
        }
        answer
    }
}

/// Starts the album worker: send it the catalogue id of an album the user opened; its tracks
/// arrive through `notifier` as [`Update::CatalogAlbumTracks`] (empty when they could not be
/// loaded). Its thread ends when the returned sender (and every clone of it) is dropped.
pub fn start_albums(notifier: Notifier) -> Sender<String> {
    start_albums_with(AppleAlbums::default(), notifier, CACHE_TTL)
}

/// [`start_albums`] with another fetcher and cache lifetime (tests).
pub fn start_albums_with<F: AlbumFetcher>(fetcher: F, notifier: Notifier, cache_ttl: Duration) -> Sender<String> {
    let (requests, from_app) = mpsc::channel::<String>();
    spawn("catalog-albums", move || album_tracks(from_app, fetcher, notifier, cache_ttl));
    requests
}

/// The album worker: asleep until asked. Requests that queued up behind a slow one are settled
/// to the latest (the app waits only for the album it shows); a remembered album is answered
/// without a request, and a fetcher that panics answers with no tracks.
fn album_tracks<F: AlbumFetcher>(from_app: Receiver<String>, mut fetcher: F, notifier: Notifier, ttl: Duration) {
    let mut cache: Cache<Vec<Song>> = Cache::new(ALBUM_CACHE, ttl);
    while let Ok(mut album_id) = from_app.recv() {
        while let Ok(later) = from_app.try_recv() {
            album_id = later;
        }
        let songs = match cache.get(&album_id, Instant::now()) {
            Some(songs) => songs,
            None => {
                let answer = std::panic::catch_unwind(AssertUnwindSafe(|| fetcher.tracks(album_id.trim())))
                    .unwrap_or_else(|_| Err(NO_ANSWER.to_string()));
                // Failures (and empty answers) are not remembered: opening it again tries again.
                let songs = answer.unwrap_or_default();
                if !songs.is_empty() {
                    cache.put(album_id.clone(), songs.clone(), Instant::now());
                }
                songs
            }
        };
        notifier.send(Update::CatalogAlbumTracks { album_id, songs });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::{inbox, Inbox};
    use prestissimo_apple::Album;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn song(id: &str) -> Song {
        Song { catalog_id: Some(id.into()), name: format!("Song {id}"), ..Song::default() }
    }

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

        fn next(&self, within: Duration) -> Option<Update> {
            let deadline = Instant::now() + within;
            loop {
                if let Some(u) = self.inbox.try_recv() {
                    return Some(u);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || self.woken.recv_timeout(left).is_err() {
                    return self.inbox.try_recv();
                }
            }
        }
    }

    /// What `next` returned, as (query, Ok(ids) or Err(message)).
    fn answer(u: Option<Update>) -> (String, Result<Vec<String>, String>) {
        match u {
            Some(Update::CatalogResults { query, found }) => {
                (query, Ok(found.songs.into_iter().map(|s| s.catalog_id.unwrap_or_default()).collect()))
            }
            Some(Update::CatalogFailed { query, message }) => (query, Err(message)),
            other => panic!("expected a catalogue answer, got {other:?}"),
        }
    }

    fn no_answer(query: &str) -> (String, Result<Vec<String>, String>) {
        (query.to_string(), Err(NO_ANSWER.to_string()))
    }

    /// A fake catalogue: records every term, answers with one song named after it (after
    /// `delay`), tracks how many searches run at once, and fails while `fail` says so.
    #[derive(Clone, Default)]
    struct Fake {
        calls: Arc<Mutex<Vec<String>>>,
        running: Arc<AtomicUsize>,
        most_running: Arc<AtomicUsize>,
        fail_next: Arc<AtomicUsize>,
        started: Arc<Mutex<Option<mpsc::Sender<String>>>>,
    }

    impl Fake {
        fn searcher(&self, delay: Duration) -> impl Searcher {
            let f = self.clone();
            move |term: &str, limit: u32| {
                assert_eq!(limit, RESULT_LIMIT);
                f.calls.lock().unwrap().push(term.to_string());
                if let Some(tx) = f.started.lock().unwrap().as_ref() {
                    let _ = tx.send(term.to_string());
                }
                let now = f.running.fetch_add(1, Ordering::SeqCst) + 1;
                f.most_running.fetch_max(now, Ordering::SeqCst);
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                f.running.fetch_sub(1, Ordering::SeqCst);
                if f.fail_next.load(Ordering::SeqCst) > 0 {
                    f.fail_next.fetch_sub(1, Ordering::SeqCst);
                    return Err("offline".to_string());
                }
                Ok(vec![song(&format!("id:{}", term.to_lowercase()))])
            }
        }

        /// Reports on the returned receiver each search as it starts.
        fn report_starts(&self) -> mpsc::Receiver<String> {
            let (tx, rx) = mpsc::channel();
            *self.started.lock().unwrap() = Some(tx);
            rx
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    fn tuning(debounce_ms: u64) -> Tuning {
        Tuning { debounce: Duration::from_millis(debounce_ms), ..Tuning::default() }
    }

    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn a_burst_of_1000_query_changes_costs_one_search_for_the_latest_query() {
        // Largest plausible burst, at the real debounce: a 1,000-key paste or key repeat, every
        // key a new query, all inside one debounce window.
        let fake = Fake::default();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::ZERO), n, Tuning::default());
        let queries: Vec<String> = (0..1000).map(|i| format!("electric blue {i:04}")).collect();
        let t = Instant::now();
        let mut last_sent = t;
        for q in &queries {
            last_sent = Instant::now();
            tx.send(q.clone()).unwrap();
        }
        let sending = t.elapsed();
        let got = answer(answers.next(LONG));
        let waited = last_sent.elapsed();
        assert_eq!(got, ("electric blue 0999".to_string(), Ok(vec!["id:electric blue 0999".to_string()])));
        assert_eq!(fake.calls(), ["electric blue 0999"], "one search, for the latest query");
        assert!(sending < Duration::from_millis(50), "1,000 sends took {sending:?}");
        assert!(waited >= DEBOUNCE, "answered after {waited:?}, before the query rested");
        assert!(waited < DEBOUNCE + Duration::from_millis(250), "answered after {waited:?}");
        assert!(answers.next(DEBOUNCE + Duration::from_millis(100)).is_none(), "and nothing more");
        assert_eq!(fake.calls().len(), 1);
    }

    #[test]
    fn the_query_must_rest_for_the_debounce_and_the_latest_wins() {
        let fake = Fake::default();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::ZERO), n, tuning(200));
        // Keys 30 ms apart keep pushing the search back.
        for q in ["ne", "neo", "neon"] {
            tx.send(q.into()).unwrap();
            std::thread::sleep(Duration::from_millis(30));
        }
        let last = Instant::now();
        tx.send("neon r".into()).unwrap();
        let got = answer(answers.next(LONG));
        assert!(last.elapsed() >= Duration::from_millis(200), "searched before the query rested");
        assert_eq!(got.0, "neon r");
        assert_eq!(fake.calls(), ["neon r"]);
        // A query after the answer is a new search.
        tx.send("neon rain".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)).0, "neon rain");
        assert_eq!(fake.calls(), ["neon r", "neon rain"]);
    }

    #[test]
    fn a_query_seen_before_is_answered_from_the_cache_until_it_expires() {
        let fake = Fake::default();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::ZERO), n, Tuning { cache_ttl: Duration::from_millis(400), ..tuning(10) });
        tx.send("Neon".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), ("Neon".into(), Ok(vec!["id:neon".into()])));
        // Same search in other clothes: case and outer spaces do not matter.
        tx.send("  neon ".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), ("  neon ".into(), Ok(vec!["id:neon".into()])));
        assert_eq!(fake.calls(), ["Neon"], "the second answer came from the cache");
        std::thread::sleep(Duration::from_millis(450));
        tx.send("neon".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)).0, "neon");
        assert_eq!(fake.calls(), ["Neon", "neon"], "an expired answer is fetched again");
    }

    #[test]
    fn the_cache_keeps_the_last_64_queries() {
        let fake = Fake::default();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::ZERO), n, tuning(2));
        let t = Instant::now();
        for i in 0..=CACHE_QUERIES {
            tx.send(format!("q{i:03}")).unwrap();
            assert_eq!(answer(answers.next(LONG)).0, format!("q{i:03}"));
        }
        assert_eq!(fake.calls().len(), CACHE_QUERIES + 1);
        // The newest 64 are remembered; the first was pushed out.
        tx.send(format!("q{:03}", CACHE_QUERIES)).unwrap();
        assert_eq!(answer(answers.next(LONG)).0, format!("q{:03}", CACHE_QUERIES));
        tx.send("q001".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)).0, "q001");
        assert_eq!(fake.calls().len(), CACHE_QUERIES + 1, "remembered queries cost no search");
        tx.send("q000".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)).0, "q000");
        assert_eq!(fake.calls().len(), CACHE_QUERIES + 2, "the oldest was forgotten");
        assert!(t.elapsed() < Duration::from_secs(3), "68 searches took {:?}", t.elapsed());
    }

    #[test]
    fn only_one_request_is_in_flight_and_queries_typed_meanwhile_settle_to_the_latest() {
        let fake = Fake::default();
        let started = fake.report_starts();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::from_millis(300)), n, tuning(20));
        tx.send("first".into()).unwrap();
        assert_eq!(started.recv_timeout(LONG).unwrap(), "first");
        // While "first" is with Apple Music, the user keeps typing (each query rests a little).
        for q in ["second", "third", "fourth"] {
            tx.send(q.into()).unwrap();
            std::thread::sleep(Duration::from_millis(30));
        }
        // The answer for "first" is not sent: the user typed past it (the app would ignore it).
        assert_eq!(answer(answers.next(LONG)), ("fourth".into(), Ok(vec!["id:fourth".into()])));
        assert_eq!(fake.calls(), ["first", "fourth"]);
        assert_eq!(fake.most_running.load(Ordering::SeqCst), 1, "never two requests at once");
        assert!(answers.next(Duration::from_millis(100)).is_none(), "and nothing more");
    }

    #[test]
    fn a_query_typed_during_a_slow_request_goes_out_as_soon_as_that_request_ends() {
        // The real debounce; every search takes 600 ms.
        let delay = Duration::from_millis(600);
        let fake = Fake::default();
        let started = fake.report_starts();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(delay), n, Tuning::default());
        tx.send("first".into()).unwrap();
        assert_eq!(started.recv_timeout(LONG).unwrap(), "first");
        let first_started = Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        tx.send("second".into()).unwrap();
        // "second" rested long before "first" came back: no debounce after the request ends.
        assert_eq!(started.recv_timeout(LONG).unwrap(), "second");
        let gap = first_started.elapsed();
        assert!(gap >= delay, "two requests overlapped: {gap:?}");
        assert!(gap < delay + Duration::from_millis(150), "\"second\" went out {gap:?} after \"first\", a debounce late");
        assert_eq!(answer(answers.next(LONG)), ("second".into(), Ok(vec!["id:second".into()])));
        assert_eq!(fake.most_running.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_remembered_query_is_answered_at_once_while_a_slow_request_is_out() {
        let fake = Fake::default();
        let started = fake.report_starts();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::from_millis(400)), n, tuning(10));
        tx.send("neon".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)).0, "neon");
        tx.send("slow one".into()).unwrap();
        started.recv_timeout(LONG).unwrap();
        assert_eq!(started.recv_timeout(LONG).unwrap(), "slow one");
        let t = Instant::now();
        tx.send("Neon".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), ("Neon".into(), Ok(vec!["id:neon".into()])));
        assert!(t.elapsed() < Duration::from_millis(200), "the cached answer waited {:?}", t.elapsed());
        assert!(answers.next(Duration::from_millis(600)).is_none(), "\"slow one\" was typed past");
        assert_eq!(fake.calls(), ["neon", "slow one"]);
    }

    #[test]
    fn a_request_slower_than_the_patience_is_reported_and_its_answer_still_comes() {
        let fake = Fake::default();
        let started = fake.report_starts();
        let (n, answers) = Answers::new();
        let patience = Duration::from_millis(100);
        let tx = start_with(fake.searcher(Duration::from_millis(400)), n, Tuning { patience, ..tuning(20) });
        tx.send("slow".into()).unwrap();
        assert_eq!(started.recv_timeout(LONG).unwrap(), "slow");
        let t = Instant::now();
        assert_eq!(answer(answers.next(LONG)), no_answer("slow"));
        let told = t.elapsed();
        assert!(told < patience + Duration::from_millis(150), "told after {told:?}");
        assert_eq!(answer(answers.next(LONG)), ("slow".into(), Ok(vec!["id:slow".into()])), "the late answer still comes");

        // A query that rests behind a request already too slow is told at once, then searched
        // when that request ends, with no second "did not answer" for it.
        tx.send("slower".into()).unwrap();
        assert_eq!(started.recv_timeout(LONG).unwrap(), "slower");
        assert_eq!(answer(answers.next(LONG)), no_answer("slower"));
        let t = Instant::now();
        tx.send("third".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), no_answer("third"));
        assert!(t.elapsed() < Duration::from_millis(150), "told after {:?}", t.elapsed());
        assert_eq!(answer(answers.next(LONG)), ("third".into(), Ok(vec!["id:third".into()])));
        assert_eq!(fake.calls(), ["slow", "slower", "third"]);
        assert_eq!(fake.most_running.load(Ordering::SeqCst), 1, "never two requests at once");
        assert!(answers.next(Duration::from_millis(100)).is_none());
    }

    #[test]
    fn a_search_that_panics_is_reported_and_the_worker_keeps_serving() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let searcher = move |term: &str, _limit: u32| -> Result<Vec<Song>, String> {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("a bug in the answer reader");
            }
            Ok(vec![song(term)])
        };
        let (n, answers) = Answers::new();
        let tx = start_with(searcher, n, tuning(10));
        tx.send("boom".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), no_answer("boom"));
        tx.send("calm".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), ("calm".into(), Ok(vec!["calm".into()])));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failure_is_reported_short_and_not_remembered() {
        let fake = Fake::default();
        fake.fail_next.store(1, Ordering::SeqCst);
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::ZERO), n, tuning(10));
        tx.send("golden".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), ("golden".into(), Err("offline".into())));
        tx.send("golden".into()).unwrap();
        assert_eq!(answer(answers.next(LONG)), ("golden".into(), Ok(vec!["id:golden".into()])));
        assert_eq!(fake.calls(), ["golden", "golden"], "the failure was not cached");
    }

    #[test]
    fn short_queries_are_never_searched() {
        let fake = Fake::default();
        let (n, answers) = Answers::new();
        let tx = start_with(fake.searcher(Duration::ZERO), n, tuning(10));
        for q in ["", " ", "a", "  b  ", "é"] {
            tx.send(q.into()).unwrap();
            assert!(answers.next(Duration::from_millis(80)).is_none(), "{q:?} was answered");
        }
        assert!(fake.calls().is_empty());
        assert!(searchable("ab") && searchable(" é1 ") && !searchable(" x\t"));
    }

    #[test]
    fn the_threads_end_when_the_app_drops_the_sender() {
        let fake = Fake::default();
        let (n, _answers) = Answers::new();
        // The searcher holds `alive`; it is dropped when the last thread holding it ends.
        let (alive, gone) = mpsc::channel::<()>();
        let mut inner = fake.searcher(Duration::ZERO);
        let searcher = move |term: &str, limit: u32| {
            let _keep = &alive;
            inner.search(term, limit).map(|found| found.songs)
        };
        let tx = start_with(searcher, n, tuning(50));
        tx.send("half typed".into()).unwrap();
        drop(tx);
        assert_eq!(gone.recv_timeout(LONG), Err(RecvTimeoutError::Disconnected), "the threads ended");
        assert!(fake.calls().is_empty(), "a query still settling when the app quit is not searched");
    }

    #[test]
    fn errors_become_a_few_words() {
        let cases = [
            ("no Apple Music user token: set PRESTISSIMO_USER_TOKEN or put it in C:\\x", "not signed in to Apple Music"),
            ("GET /v1/catalog/us/search: io: An existing connection was forcibly closed", "offline"),
            ("GET /v1/me/storefront: host not found", "offline"),
            ("GET /v1/catalog/us/search: timeout: global", "offline"),
            ("GET /v1/catalog/us/search: HTTP 401: unauthorized", "Apple Music sign-in expired"),
            ("GET /v1/me/storefront: HTTP 403: user token rejected", "Apple Music sign-in expired"),
            ("GET /v1/catalog/us/search: HTTP 500: oops", "Apple Music did not answer"),
            // Apple Music answered: whatever its body says, the status decides.
            ("GET /v1/catalog/us/search: HTTP 503: <title>Connection pool exhausted</title>", "Apple Music did not answer"),
            ("GET /v1/catalog/us/search: HTTP 502: radio: upstream network timed out (dns)", "Apple Music did not answer"),
            ("GET /v1/catalog/us/search: HTTP 400: audio: bad term", "Apple Music did not answer"),
            ("GET https://example.invalid/a.js: HTTP 404", "Apple Music did not answer"),
            // Not a status: "http" without exactly three digits after it.
            ("GET /v1/catalog/us/search: http 2 stream: connection reset", "offline"),
            ("GET /v1/catalog/us/search: http 5034: dns", "offline"),
            ("expected value at line 1 column 1", "Apple Music did not answer"),
        ];
        for (error, want) in cases {
            assert_eq!(short_message(&anyhow::anyhow!("{error}")), want, "{error}");
        }
        // Wrapped errors are read through their whole chain.
        let e = anyhow::anyhow!("io: refused").context("GET /v1/catalog/us/search");
        assert_eq!(short_message(&e), "offline");
        let e = anyhow::anyhow!("HTTP 401: expired").context("GET /v1/catalog/us/search");
        assert_eq!(short_message(&e), "Apple Music sign-in expired");
        assert_eq!(http_status("get x: http 503: up"), Some(503));
        assert_eq!(http_status("get x: http é03"), None);
    }

    #[test]
    fn a_client_whose_tokens_were_refused_is_dropped_and_others_are_kept() {
        // The real searcher keeps its client only while `keeps_client` says so; a refused one is
        // dropped, so the next search runs Client::new and reads the token again.
        let message = |e: &str| short_message(&anyhow::anyhow!("{e}"));
        for refused in ["GET /v1/catalog/us/search: HTTP 401: unauthorized", "GET /v1/catalog/us/search: HTTP 403: forbidden"] {
            assert!(!keeps_client(&message(refused)), "{refused}");
        }
        assert!(!keeps_client(NOT_SIGNED_IN));
        for kept in [
            "GET /v1/catalog/us/search: io: connection reset",
            "GET /v1/catalog/us/search: HTTP 503: connection pool exhausted",
            "GET /v1/catalog/us/search: HTTP 429: slow down",
            "expected value at line 1 column 1",
        ] {
            assert!(keeps_client(&message(kept)), "{kept}");
        }
    }

    #[test]
    fn the_real_searcher_has_no_client_until_the_first_search() {
        // Constructing it (as `start` does) reads no token and opens no connection.
        assert!(!AppleSearcher::default().client.holds());
        assert!(!AppleAlbums::default().client.holds());
    }

    // ---- every kind in one answer ----

    /// A catalogue that finds, for each term, one song, one album (unless the term says
    /// "single"), an artist, a playlist, a station, a radio show and a Top Result; counts its
    /// searches.
    #[derive(Clone, Default)]
    struct EveryKind {
        calls: Arc<AtomicUsize>,
    }

    impl Searcher for EveryKind {
        fn search(&mut self, term: &str, limit: u32) -> Result<Found, String> {
            use prestissimo_apple::browse::{Item, Show, Station};
            use prestissimo_apple::{Artist, Playlist};
            assert_eq!(limit, RESULT_LIMIT);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let term = term.to_lowercase();
            let albums = if term.contains("single") {
                Vec::new()
            } else {
                vec![Album { catalog_id: Some(format!("al:{term}")), name: format!("Album {term}"), ..Album::default() }]
            };
            let artist = Artist { catalog_id: Some(format!("ar:{term}")), name: format!("Artist {term}"), ..Artist::default() };
            Ok(Found {
                top: vec![Item::Artist(artist.clone())],
                songs: vec![song(&format!("id:{term}"))],
                albums,
                artists: vec![artist],
                playlists: vec![Playlist { catalog_id: Some(format!("pl.{term}")), ..Playlist::default() }],
                stations: vec![Station { id: format!("ra.{term}"), ..Station::default() }],
                shows: vec![Show { id: format!("show:{term}"), ..Show::default() }],
            })
        }
    }

    /// Every kind of an answer, as (query, ids by kind).
    fn kinds_of(u: Option<Update>) -> (String, Vec<Vec<String>>) {
        use prestissimo_apple::browse::Item;
        match u {
            Some(Update::CatalogResults { query, found }) => {
                let id = |o: &Option<String>| o.clone().unwrap_or_default();
                let top = found
                    .top
                    .iter()
                    .map(|i| match i {
                        Item::Artist(a) => id(&a.catalog_id),
                        other => format!("{other:?}"),
                    })
                    .collect();
                let ids = vec![
                    top,
                    found.songs.iter().map(|s| id(&s.catalog_id)).collect(),
                    found.albums.iter().map(|a| id(&a.catalog_id)).collect(),
                    found.artists.iter().map(|a| id(&a.catalog_id)).collect(),
                    found.playlists.iter().map(|p| id(&p.catalog_id)).collect(),
                    found.stations.iter().map(|s| s.id.clone()).collect(),
                    found.shows.iter().map(|s| s.id.clone()).collect(),
                ];
                (query, ids)
            }
            other => panic!("expected a catalogue answer, got {other:?}"),
        }
    }

    fn every(term: &str, album: bool) -> Vec<Vec<String>> {
        let one = |s: String| vec![s];
        vec![
            one(format!("ar:{term}")),
            one(format!("id:{term}")),
            if album { one(format!("al:{term}")) } else { Vec::new() },
            one(format!("ar:{term}")),
            one(format!("pl.{term}")),
            one(format!("ra.{term}")),
            one(format!("show:{term}")),
        ]
    }

    #[test]
    fn one_message_carries_every_kind_also_from_the_cache() {
        let searcher = EveryKind::default();
        let calls = searcher.calls.clone();
        let (n, answers) = Answers::new();
        let tx = start_with(searcher, n, tuning(10));
        tx.send("Neon".into()).unwrap();
        // One message, for the query as typed: Top Results and every section.
        assert_eq!(kinds_of(answers.next(LONG)), ("Neon".into(), every("neon", true)));
        assert!(answers.next(Duration::from_millis(100)).is_none(), "and nothing after it");
        // The cache answers with all of it too.
        tx.send(" neon".into()).unwrap();
        assert_eq!(kinds_of(answers.next(LONG)), (" neon".into(), every("neon", true)));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one request per query");
        // No albums found: the rest still comes, in the one message.
        tx.send("single".into()).unwrap();
        assert_eq!(kinds_of(answers.next(LONG)), ("single".into(), every("single", false)));
        assert!(answers.next(Duration::from_millis(100)).is_none(), "nothing more");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn an_answer_for_a_query_typed_past_is_not_sent_whatever_it_holds() {
        let searcher = EveryKind::default();
        let started = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = started.clone();
        let mut inner = searcher.clone();
        let slow = move |term: &str, limit: u32| -> Result<Found, String> {
            log.lock().unwrap().push(term.to_string());
            std::thread::sleep(Duration::from_millis(150));
            inner.search(term, limit)
        };
        struct Slow<F>(F);
        impl<F: FnMut(&str, u32) -> Result<Found, String> + Send + 'static> Searcher for Slow<F> {
            fn search(&mut self, term: &str, limit: u32) -> Result<Found, String> {
                (self.0)(term, limit)
            }
        }
        let (n, answers) = Answers::new();
        let tx = start_with(Slow(slow), n, tuning(10));
        tx.send("first".into()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        tx.send("second".into()).unwrap();
        // "first" was typed past while it was out: none of it comes.
        assert_eq!(kinds_of(answers.next(LONG)), ("second".into(), every("second", true)));
        assert!(answers.next(Duration::from_millis(100)).is_none());
        assert_eq!(*started.lock().unwrap(), ["first", "second"]);
    }

    /// The tracks of an album answer, as (album id, song ids).
    fn tracks_of(u: Option<Update>) -> (String, Vec<String>) {
        match u {
            Some(Update::CatalogAlbumTracks { album_id, songs }) => {
                (album_id, songs.into_iter().map(|s| s.catalog_id.unwrap_or_default()).collect())
            }
            other => panic!("expected album tracks, got {other:?}"),
        }
    }

    fn tracks(id: &str) -> (String, Vec<String>) {
        (id.to_string(), vec![format!("{id}/1"), format!("{id}/2")])
    }

    #[test]
    fn an_opened_albums_tracks_come_back_remembered_and_a_failure_is_an_empty_answer() {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = calls.clone();
        let fetcher = move |id: &str| -> Result<Vec<Song>, String> {
            log.lock().unwrap().push(id.to_string());
            match id {
                "offline" => Err("offline".into()),
                "boom" => panic!("a bug in the answer reader"),
                _ => Ok(vec![song(&format!("{id}/1")), song(&format!("{id}/2"))]),
            }
        };
        let (n, answers) = Answers::new();
        let tx = start_albums_with(fetcher, n, CACHE_TTL);
        tx.send("1500".into()).unwrap();
        assert_eq!(tracks_of(answers.next(LONG)), tracks("1500"));
        tx.send("offline".into()).unwrap();
        assert_eq!(tracks_of(answers.next(LONG)), ("offline".into(), vec![]));
        tx.send("boom".into()).unwrap();
        assert_eq!(tracks_of(answers.next(LONG)), ("boom".into(), vec![]));
        // Opened again: answered from memory; a failure is asked again.
        tx.send("1500".into()).unwrap();
        assert_eq!(tracks_of(answers.next(LONG)), tracks("1500"));
        tx.send("offline".into()).unwrap();
        assert_eq!(tracks_of(answers.next(LONG)).1, Vec::<String>::new());
        assert_eq!(*calls.lock().unwrap(), ["1500", "offline", "boom", "offline"]);
        assert!(answers.next(Duration::from_millis(100)).is_none(), "one answer per request");
    }

    #[test]
    fn album_requests_queued_behind_a_slow_one_settle_to_the_latest() {
        let (release, gate) = mpsc::channel::<()>();
        let (started_tx, started) = mpsc::channel::<String>();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = calls.clone();
        let fetcher = move |id: &str| -> Result<Vec<Song>, String> {
            log.lock().unwrap().push(id.to_string());
            let _ = started_tx.send(id.to_string());
            if id == "slow" {
                let _ = gate.recv_timeout(LONG);
            }
            Ok(vec![song(&format!("{id}/1")), song(&format!("{id}/2"))])
        };
        let (n, answers) = Answers::new();
        let tx = start_albums_with(fetcher, n, CACHE_TTL);
        tx.send("slow".into()).unwrap();
        assert_eq!(started.recv_timeout(LONG).unwrap(), "slow");
        // The user went back and opened two more while it was out.
        tx.send("second".into()).unwrap();
        tx.send("third".into()).unwrap();
        release.send(()).unwrap();
        assert_eq!(tracks_of(answers.next(LONG)), tracks("slow"));
        assert_eq!(tracks_of(answers.next(LONG)), tracks("third"));
        assert!(answers.next(Duration::from_millis(100)).is_none());
        assert_eq!(*calls.lock().unwrap(), ["slow", "third"]);
    }

    #[test]
    fn the_album_thread_ends_when_the_app_drops_the_sender() {
        let (alive, gone) = mpsc::channel::<()>();
        let fetcher = move |_: &str| -> Result<Vec<Song>, String> {
            let _keep = &alive;
            Ok(Vec::new())
        };
        let (n, _answers) = Answers::new();
        let tx = start_albums_with(fetcher, n, CACHE_TTL);
        drop(tx);
        assert_eq!(gone.recv_timeout(LONG), Err(RecvTimeoutError::Disconnected), "the thread ended");
    }
}
