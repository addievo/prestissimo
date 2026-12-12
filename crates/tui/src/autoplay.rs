//! Autoplay: when the queue is about to run out, more music like its last song, found off the UI
//! thread.
//!
//! When the last song of the queue starts (repeat off, Autoplay on), the app hands a [`Request`]
//! to [`start`]'s sender: the last song's catalogue id (the seed) and the songs to leave out (the
//! queue and what played this session). A channel send is all the UI thread pays. One thread,
//! asleep on its channel otherwise, serves the requests one at a time (when several wait, only
//! the latest is served: the app ignores answers for any other seed) and answers with
//! [`Update::AutoplaySongs`] through the [`Notifier`], which wakes the UI loop. A failure is an
//! empty answer, and the queue simply ends.
//!
//! The songs: the seed's main artist (the catalogue song's artists), that artist's similar
//! artists (its `similar-artists` view) and each one's `top-songs` view; [`pick`] makes the list.
//! The Apple Music client is created on the first request, so a session whose queue never runs
//! out never touches the network from here. The catalogue is a [`Source`], so tests use a fake.

use crate::inbox::{Notifier, Update};
use prestissimo_apple::{Artist, Song};
use std::collections::{HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{self, Receiver, Sender};

/// About this many songs per answer.
pub const TARGET: usize = 20;
/// At most this many similar artists contribute.
pub const SIMILAR_ARTISTS: usize = 6;
/// At most this many songs from each similar artist.
pub const PER_SIMILAR: usize = 3;
/// At most this many of the seed artist's other top songs.
pub const SEED_SONGS: usize = 10;
/// Items asked of each artist view (similar artists, top songs).
pub const VIEW_LIMIT: u32 = 10;

/// What the app asks for: songs to follow `seed`, none of them in `exclude` or
/// `exclude_recordings`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// The catalogue id of the song that ends the queue.
    pub seed: String,
    /// Catalogue ids already in the queue or played this session.
    pub exclude: HashSet<String>,
    /// The same songs as recordings ([`recording_key`]: the seed among them), so another release
    /// of one (a remaster, a compilation's copy, under another catalogue id) is left out too.
    pub exclude_recordings: HashSet<(String, String)>,
}

/// What makes two songs the same recording whatever their catalogue ids (an album's track and
/// its copy on a compilation or a remaster): name and artist, folded as library search folds
/// them. None for a name with no letters or digits, which tells nothing apart.
pub fn recording_key(name: &str, artist: &str) -> Option<(String, String)> {
    let name = prestissimo_library::fold(name);
    (!name.is_empty()).then(|| (name, prestissimo_library::fold(artist)))
}

/// Apple Music's catalogue as Autoplay uses it.
pub trait Source: Send + 'static {
    /// The artists of a catalogue song, its main artist first.
    fn song_artists(&mut self, song_id: &str) -> anyhow::Result<Vec<Artist>>;
    /// Artists like this one, most similar first, at most `limit`.
    fn similar_artists(&mut self, artist_id: &str, limit: u32) -> anyhow::Result<Vec<Artist>>;
    /// The artist's most popular songs, at most `limit`.
    fn top_songs(&mut self, artist_id: &str, limit: u32) -> anyhow::Result<Vec<Song>>;
}

/// The real catalogue: a [`prestissimo_apple::Client`], created on the first request (and tried
/// again on the next one when creating it failed, say while offline). A client whose tokens Apple
/// Music refused is dropped, so the next request reads them again (the user may have signed in
/// meanwhile).
#[derive(Default)]
pub struct AppleSource {
    /// Made again once the sign-in changed (see [`crate::signin::Kept`]).
    client: crate::signin::Kept<prestissimo_apple::Client>,
}

impl AppleSource {
    fn with<T>(&mut self, call: impl FnOnce(&prestissimo_apple::Client) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let (client, stamp) = self.client.take_or(prestissimo_apple::Client::new)?;
        let answer = call(&client);
        let refused = answer.as_ref().err().is_some_and(|e| {
            let text = format!("{e:#}");
            text.contains("HTTP 401") || text.contains("HTTP 403")
        });
        if !refused {
            self.client.keep(client, stamp);
        }
        answer
    }
}

impl Source for AppleSource {
    fn song_artists(&mut self, song_id: &str) -> anyhow::Result<Vec<Artist>> {
        self.with(|c| c.song_artists(song_id))
    }
    fn similar_artists(&mut self, artist_id: &str, limit: u32) -> anyhow::Result<Vec<Artist>> {
        self.with(|c| c.similar_artists(artist_id, limit))
    }
    fn top_songs(&mut self, artist_id: &str, limit: u32) -> anyhow::Result<Vec<Song>> {
        self.with(|c| c.artist_top_songs(artist_id, limit))
    }
}

/// Starts the Autoplay worker; send it requests, answers arrive through `notifier`. Its thread
/// ends when the returned sender (and every clone of it) is dropped.
pub fn start(notifier: Notifier) -> Sender<Request> {
    start_with(AppleSource::default(), notifier)
}

/// [`start`] with another catalogue (tests).
pub fn start_with<S: Source>(source: S, notifier: Notifier) -> Sender<Request> {
    let (tx, rx) = mpsc::channel::<Request>();
    std::thread::Builder::new().name("autoplay".into()).spawn(move || serve(rx, source, notifier)).expect("spawning the Autoplay thread");
    tx
}

/// Serves requests until the app drops its sender. A source that panics is an empty answer, so
/// the next request is still served.
fn serve<S: Source>(requests: Receiver<Request>, mut source: S, notifier: Notifier) {
    while let Ok(mut request) = requests.recv() {
        // Only the latest request matters: the app ignores answers for any other seed.
        while let Ok(newer) = requests.try_recv() {
            request = newer;
        }
        let songs = std::panic::catch_unwind(AssertUnwindSafe(|| find(&mut source, &request))).unwrap_or_default();
        notifier.send(Update::AutoplaySongs { seed: request.seed, songs });
    }
}

/// Finds the songs for one request (blocking on `source`): the seed's main artist, its similar
/// artists and their top songs, through [`pick`]. Empty when the seed's artist cannot be found;
/// a similar artist whose songs cannot be had is left out.
pub fn find<S: Source + ?Sized>(source: &mut S, request: &Request) -> Vec<Song> {
    let Ok(artists) = source.song_artists(&request.seed) else { return Vec::new() };
    let by_seed: Vec<String> = artists.into_iter().filter_map(|a| a.catalog_id).collect();
    let Some(main) = by_seed.first().cloned() else { return Vec::new() };
    let seed_top = source.top_songs(&main, VIEW_LIMIT).unwrap_or_default();
    let mut chosen: HashSet<String> = by_seed.into_iter().collect();
    let similar: Vec<String> = source
        .similar_artists(&main, VIEW_LIMIT)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|a| a.catalog_id)
        .filter(|id| chosen.insert(id.clone()))
        .take(SIMILAR_ARTISTS)
        .collect();
    let similar_top: Vec<Vec<Song>> = similar.iter().map(|id| source.top_songs(id, VIEW_LIMIT).unwrap_or_default()).collect();
    pick(request, seed_top, similar_top)
}

/// Autoplay's list, about [`TARGET`] songs: the seed artist's other top songs (up to
/// [`SEED_SONGS`]) and up to [`PER_SIMILAR`] top songs from each of up to [`SIMILAR_ARTISTS`]
/// similar artists, interleaved: one of the seed artist's, then two from the similar artists in
/// turn, and so on (whichever side runs out, the other carries on). Only playable songs, never
/// the seed, nothing the request leaves out (by catalogue id, or by recording: another release
/// of a queued or played song under another id), and no song twice (by either).
pub fn pick(request: &Request, seed_top: Vec<Song>, similar_top: Vec<Vec<Song>>) -> Vec<Song> {
    let (exclude, recordings) = (&request.exclude, &request.exclude_recordings);
    let mut ids: HashSet<String> = HashSet::from([request.seed.clone()]);
    let mut names: HashSet<(String, String)> = HashSet::new();
    let mut keep = |songs: Vec<Song>, max: usize| -> VecDeque<Song> {
        songs
            .into_iter()
            .filter(|s| {
                let Some(id) = s.catalog_id.as_deref() else { return false };
                if exclude.contains(id) || ids.contains(id) {
                    return false;
                }
                if let Some(key) = recording_key(&s.name, &s.artist) {
                    if recordings.contains(&key) || !names.insert(key) {
                        return false;
                    }
                }
                ids.insert(id.to_string());
                true
            })
            .take(max)
            .collect()
    };
    let mut own = keep(seed_top, SEED_SONGS);
    let mut others: Vec<VecDeque<Song>> = similar_top.into_iter().take(SIMILAR_ARTISTS).map(|t| keep(t, PER_SIMILAR)).collect();
    let mut out = Vec::with_capacity(TARGET);
    let mut turn = 0;
    while out.len() < TARGET {
        let before = out.len();
        out.extend(own.pop_front());
        for _ in 0..2 {
            if out.len() < TARGET {
                out.extend(next_in_turn(&mut others, &mut turn));
            }
        }
        if out.len() == before {
            break;
        }
    }
    out
}

/// The next song from the similar artists, each in turn (one with none left is passed over).
fn next_in_turn(others: &mut [VecDeque<Song>], turn: &mut usize) -> Option<Song> {
    for _ in 0..others.len() {
        let i = *turn % others.len();
        *turn += 1;
        if let Some(s) = others[i].pop_front() {
            return Some(s);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::inbox;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn song(id: &str, artist: &str) -> Song {
        Song { catalog_id: Some(id.into()), name: format!("Song {id}"), artist: artist.into(), duration_ms: 200_000, ..Song::default() }
    }

    /// `n` top songs of artist `a`, ids `a1`, `a2`, ...
    fn top(a: &str, n: usize) -> Vec<Song> {
        (1..=n).map(|i| song(&format!("{a}{i}"), a)).collect()
    }

    fn ids(songs: &[Song]) -> Vec<String> {
        songs.iter().map(|s| s.catalog_id.clone().unwrap_or_default()).collect()
    }

    /// A request for `seed` that leaves nothing else out.
    fn none(seed: &str) -> Request {
        Request { seed: seed.into(), ..Request::default() }
    }

    #[test]
    fn about_twenty_songs_interleaving_the_seed_artist_with_six_similar_ones() {
        let similar: Vec<Vec<Song>> = ["a", "b", "c", "d", "e", "f", "g"].iter().map(|a| top(a, 10)).collect();
        let got = pick(&none("s1"), top("s", 10), similar);
        assert_eq!(
            ids(&got),
            ["s2", "a1", "b1", "s3", "c1", "d1", "s4", "e1", "f1", "s5", "a2", "b2", "s6", "c2", "d2", "s7", "e2", "f2", "s8", "a3"],
            "one of the seed artist's, then two similar artists' in turn; the seed itself never"
        );
        assert_eq!(got.len(), TARGET);
        assert!(!ids(&got).iter().any(|id| id.starts_with('g')), "at most six similar artists");
        for a in ["a", "b", "c", "d", "e", "f"] {
            let n = got.iter().filter(|s| s.artist == a).count();
            assert!((2..=3).contains(&n), "{a}: {n}");
        }
    }

    #[test]
    fn the_queue_and_what_played_are_left_out_and_nothing_comes_twice() {
        let request = Request { exclude: ["s2", "a1", "b2"].map(String::from).into(), ..none("s1") };
        let mut seed_top = top("s", 4);
        seed_top.insert(1, Song { catalog_id: None, ..song("x", "s") }); // not playable here
        seed_top.push(Song { name: "Song s3".into(), ..song("s3-remaster", "s") }); // the same recording again
        let similar = vec![vec![song("a1", "a"), song("s3", "s"), song("a2", "a")], top("b", 3)];
        let got = pick(&request, seed_top, similar);
        assert_eq!(ids(&got), ["s3", "a2", "b1", "s4", "b3"]);
    }

    #[test]
    fn another_release_of_the_seed_or_of_a_queued_or_played_song_is_left_out() {
        // The queue ends on "Bohemian Rhapsody" from a compilation (id gh1); the artist's top
        // songs list the same recording from the studio album (ao1), first. "Love of My Life"
        // played earlier this session (as lv-live), "Somebody to Love" is still queued (as sl1).
        let mut request = none("gh1");
        for (name, artist) in [("Bohemian Rhapsody", "Queen"), ("Love of My Life", "Queen"), ("Somebody to Love", "Queen")] {
            request.exclude_recordings.extend(recording_key(name, artist));
        }
        request.exclude.extend(["lv-live", "sl1"].map(String::from));
        let named = |id: &str, name: &str, artist: &str| Song { name: name.into(), ..song(id, artist) };
        let seed_top = vec![
            named("ao1", "Bohemian Rhapsody", "Queen"),
            named("ao2", "love of my life", "QUEEN"),
            named("ao3", "Don't Stop Me Now", "Queen"),
            named("ao4", "Somebody To Love!", "Queen"),
            named("ao5", "Don\u{2019}t Stop Me Now", "Queen"), // the same song again, curly apostrophe
            named("ao6", "Under Pressure", "Queen"),
        ];
        let similar = vec![vec![named("b1", "Bohemian Rhapsody", "Panic! at the Disco"), named("b2", "Bohemian Rhapsody", "Queen")]];
        let got = pick(&request, seed_top, similar);
        assert_eq!(ids(&got), ["ao3", "b1", "ao6"], "a cover by someone else is another recording");
        // A name with no letters or digits tells nothing apart: only ids count for it.
        assert_eq!(recording_key("...", "Someone"), None);
        assert_eq!(recording_key("Don't Stop", "AC/DC"), Some(("dont stop".into(), "ac dc".into())));
        let blank = Request { exclude_recordings: [("".to_string(), "s".to_string())].into(), ..none("s1") };
        let got = pick(&blank, vec![named("q1", "?", "s"), named("q2", "!", "s")], Vec::new());
        assert_eq!(ids(&got), ["q1", "q2"]);
    }

    #[test]
    fn whichever_side_runs_out_the_other_carries_on() {
        let only_seed = pick(&none("s1"), top("s", 30), Vec::new());
        assert_eq!(ids(&only_seed), (2..=11).map(|i| format!("s{i}")).collect::<Vec<_>>(), "up to ten of the seed artist's");
        let only_similar = pick(&none("s1"), vec![song("s1", "s")], vec![top("a", 5), top("b", 1)]);
        assert_eq!(ids(&only_similar), ["a1", "b1", "a2", "a3"]);
        assert!(pick(&none("s1"), Vec::new(), vec![Vec::new(); 6]).is_empty());
    }

    /// A catalogue in memory: artists per song, similar artists, top songs; records every call.
    #[derive(Clone, Default)]
    struct Fake {
        artists: HashMap<String, Vec<String>>,
        similar: HashMap<String, Vec<String>>,
        top: HashMap<String, Vec<Song>>,
        fail_top: HashSet<String>,
        calls: Arc<Mutex<Vec<String>>>,
        gate: Option<Arc<Mutex<()>>>,
        panic_on: Option<String>,
    }

    fn artist(id: &str) -> Artist {
        Artist { catalog_id: Some(id.into()), name: format!("Artist {id}"), ..Artist::default() }
    }

    impl Source for Fake {
        fn song_artists(&mut self, song_id: &str) -> anyhow::Result<Vec<Artist>> {
            self.calls.lock().unwrap().push(format!("artists {song_id}"));
            if let Some(g) = &self.gate {
                drop(g.lock().unwrap());
            }
            if self.panic_on.as_deref() == Some(song_id) {
                panic!("the catalogue fell over");
            }
            match self.artists.get(song_id) {
                Some(a) => Ok(a.iter().map(|id| artist(id)).collect()),
                None => anyhow::bail!("GET /v1/catalog/us/songs/{song_id}/artists: HTTP 503"),
            }
        }
        fn similar_artists(&mut self, artist_id: &str, limit: u32) -> anyhow::Result<Vec<Artist>> {
            assert_eq!(limit, VIEW_LIMIT);
            self.calls.lock().unwrap().push(format!("similar {artist_id}"));
            Ok(self.similar.get(artist_id).map(|v| v.iter().map(|id| artist(id)).collect()).unwrap_or_default())
        }
        fn top_songs(&mut self, artist_id: &str, limit: u32) -> anyhow::Result<Vec<Song>> {
            assert_eq!(limit, VIEW_LIMIT);
            self.calls.lock().unwrap().push(format!("top {artist_id}"));
            if self.fail_top.contains(artist_id) {
                anyhow::bail!("offline");
            }
            Ok(self.top.get(artist_id).cloned().unwrap_or_default())
        }
    }

    fn fake() -> Fake {
        let mut f = Fake::default();
        f.artists.insert("s1".into(), vec!["S".into(), "feat".into()]);
        // "feat" sings on the seed: not counted as a similar artist; "S" itself neither.
        f.similar.insert("S".into(), ["A", "S", "feat", "B", "C", "D", "E", "F", "G"].map(String::from).to_vec());
        f.top.insert("S".into(), top("s", 10));
        for a in ["A", "B", "C", "D", "E", "F", "G"] {
            f.top.insert(a.into(), top(&a.to_lowercase(), 10));
        }
        f
    }

    #[test]
    fn find_asks_for_the_seeds_artist_its_similar_artists_and_their_top_songs() {
        let mut f = fake();
        f.fail_top.insert("B".into());
        let got = find(&mut f, &Request { exclude: ["s2".to_string()].into(), ..none("s1") });
        assert_eq!(
            *f.calls.lock().unwrap(),
            ["artists s1", "top S", "similar S", "top A", "top B", "top C", "top D", "top E", "top F"],
            "six similar artists at most, never the seed's own"
        );
        assert_eq!(ids(&got)[..7], ["s3", "a1", "c1", "s4", "d1", "e1", "s5"], "B failed and is left out");
        assert_eq!(got.len(), TARGET);
        // No artist for the seed: nothing more is asked.
        let mut f = fake();
        assert!(find(&mut f, &Request { seed: "unknown".into(), ..Request::default() }).is_empty());
        assert_eq!(*f.calls.lock().unwrap(), ["artists unknown"]);
    }

    /// Waits for the next Autoplay answer (woken by the notifier, no polling).
    fn next_answer(inbox: &crate::inbox::Inbox, woken: &mpsc::Receiver<()>, within: Duration) -> Option<(String, Vec<String>)> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(u) = inbox.try_recv() {
                return match u {
                    Update::AutoplaySongs { seed, songs } => Some((seed, ids(&songs))),
                    other => panic!("expected an Autoplay answer, got {other:?}"),
                };
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || woken.recv_timeout(left).is_err() {
                return None;
            }
        }
    }

    fn hooked_inbox() -> (Notifier, crate::inbox::Inbox, mpsc::Receiver<()>) {
        let (n, inbox) = inbox();
        let (tx, woken) = mpsc::channel();
        inbox.set_waker(Arc::new(move || {
            let _ = tx.send(());
        }));
        (n, inbox, woken)
    }

    #[test]
    fn the_worker_answers_through_the_inbox_serves_only_the_latest_and_survives_a_panic() {
        let (n, inbox, woken) = hooked_inbox();
        let gate = Arc::new(Mutex::new(()));
        let mut f = fake();
        f.gate = Some(gate.clone());
        f.panic_on = Some("boom".into());
        f.artists.insert("s5".into(), vec!["S".into()]);
        let calls = f.calls.clone();
        let tx = start_with(f, n);
        // The first request is held at the catalogue while three more arrive: only the last of
        // those is served after it.
        let held = gate.lock().unwrap();
        tx.send(Request { seed: "s1".into(), ..Request::default() }).unwrap();
        while calls.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        for seed in ["s2", "s3", "s5"] {
            tx.send(Request { seed: seed.into(), ..Request::default() }).unwrap();
        }
        drop(held);
        let (seed, songs) = next_answer(&inbox, &woken, Duration::from_secs(5)).expect("an answer");
        assert_eq!(seed, "s1");
        assert_eq!(songs.len(), TARGET);
        let (seed, songs) = next_answer(&inbox, &woken, Duration::from_secs(5)).expect("an answer");
        assert_eq!(seed, "s5");
        assert!(!songs.contains(&"s5".to_string()));
        let asked: Vec<String> = calls.lock().unwrap().iter().filter(|c| c.starts_with("artists")).cloned().collect();
        assert_eq!(asked, ["artists s1", "artists s5"], "s2 and s3 were never asked");
        // A failure and a panic are empty answers, and the worker goes on.
        tx.send(Request { seed: "missing".into(), ..Request::default() }).unwrap();
        assert_eq!(next_answer(&inbox, &woken, Duration::from_secs(5)), Some(("missing".into(), vec![])));
        tx.send(Request { seed: "boom".into(), ..Request::default() }).unwrap();
        assert_eq!(next_answer(&inbox, &woken, Duration::from_secs(5)), Some(("boom".into(), vec![])));
        tx.send(Request { seed: "s1".into(), ..Request::default() }).unwrap();
        assert_eq!(next_answer(&inbox, &woken, Duration::from_secs(5)).map(|a| a.1.len()), Some(TARGET));
        // Idle: no answer without a request.
        assert_eq!(next_answer(&inbox, &woken, Duration::from_millis(50)), None);
    }

    #[test]
    fn the_thread_ends_when_the_app_drops_the_sender() {
        let (n, _inbox, _woken) = hooked_inbox();
        let f = fake();
        let alive = Arc::new(());
        struct Watch(Fake, #[allow(dead_code)] Arc<()>);
        impl Source for Watch {
            fn song_artists(&mut self, id: &str) -> anyhow::Result<Vec<Artist>> {
                self.0.song_artists(id)
            }
            fn similar_artists(&mut self, id: &str, limit: u32) -> anyhow::Result<Vec<Artist>> {
                self.0.similar_artists(id, limit)
            }
            fn top_songs(&mut self, id: &str, limit: u32) -> anyhow::Result<Vec<Song>> {
                self.0.top_songs(id, limit)
            }
        }
        let tx = start_with(Watch(f, alive.clone()), n);
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&alive) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(Arc::strong_count(&alive), 1, "the worker let go of its catalogue");
    }

    #[test]
    fn the_real_source_has_no_client_until_the_first_request() {
        let s = AppleSource::default();
        assert!(!s.client.holds());
    }
}
