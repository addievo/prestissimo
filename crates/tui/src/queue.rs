//! The play queue: an ordered list with a current position, shuffle that keeps the current song
//! first and can be undone, and repeat off/all/one. Pure data; the app decides what to send.
//!
//! Songs are shared (`Arc`) with the lists they came from, so queueing a 50,000-song playlist
//! copies pointers, not songs.
//!
//! Autoplay songs (added when the queue is about to run out, see [`crate::autoplay`]) stay at the
//! end: songs the user adds go before the Autoplay songs still to come, and shuffle keeps them last.

use crate::rng::Rng;
use prestissimo_apple::Song;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

impl Repeat {
    pub fn next(self) -> Self {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Repeat::Off => "off",
            Repeat::All => "all",
            Repeat::One => "one",
        }
    }
}

/// One queue slot. `seq` is the slot's place in the unshuffled order, unique within the queue.
#[derive(Clone, Debug)]
pub struct Entry {
    pub seq: u64,
    pub song: Arc<Song>,
    /// Added by Autoplay (listed under its own header in the queue view).
    pub autoplay: bool,
}

/// Invariant: when shuffle is off, `items` is sorted by `seq`.
#[derive(Clone, Debug, Default)]
pub struct Queue {
    items: Vec<Entry>,
    pos: Option<usize>,
    shuffle: bool,
    repeat: Repeat,
    next_seq: u64,
    /// How many entries are Autoplay's (so a queue without any never scans for them).
    autoplay: usize,
}

impl Queue {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Index of the current song in play order.
    pub fn pos(&self) -> Option<usize> {
        self.pos
    }

    pub fn current(&self) -> Option<&Song> {
        self.pos.and_then(|p| self.items.get(p)).map(|e| &*e.song)
    }

    pub fn get(&self, i: usize) -> Option<&Song> {
        self.items.get(i).map(|e| &*e.song)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.items
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    pub fn cycle_repeat(&mut self) -> Repeat {
        self.repeat = self.repeat.next();
        self.repeat
    }

    /// Replaces the queue with `songs`, the first one current. With shuffle on, the rest are
    /// shuffled and the first stays first.
    pub fn replace<S: Into<Arc<Song>>>(&mut self, songs: impl IntoIterator<Item = S>, rng: &mut Rng) {
        self.items = songs.into_iter().enumerate().map(|(i, song)| Entry { seq: i as u64, song: song.into(), autoplay: false }).collect();
        self.next_seq = self.items.len() as u64;
        self.autoplay = 0;
        self.pos = (!self.items.is_empty()).then_some(0);
        if self.shuffle && self.items.len() > 2 {
            rng.shuffle(&mut self.items[1..]);
        }
    }

    /// Appends to the end of the queue (and of the unshuffled order), but before the Autoplay
    /// songs still to come: those only fill in after everything the user chose.
    pub fn add<S: Into<Arc<Song>>>(&mut self, songs: impl IntoIterator<Item = S>) {
        match self.next_autoplay() {
            None => self.push(songs, false),
            Some(at) => {
                let songs: Vec<Arc<Song>> = songs.into_iter().map(Into::into).collect();
                // In the unshuffled order too: before the first of the Autoplay songs to come.
                let first_seq = self.items[at..].iter().filter(|e| e.autoplay).map(|e| e.seq).min().unwrap_or(self.next_seq);
                self.splice_at(at, first_seq, songs);
            }
        }
    }

    /// Appends songs Autoplay found, at the very end (and at the end of the unshuffled order).
    pub fn add_autoplay<S: Into<Arc<Song>>>(&mut self, songs: impl IntoIterator<Item = S>) {
        self.push(songs, true);
    }

    fn push<S: Into<Arc<Song>>>(&mut self, songs: impl IntoIterator<Item = S>, autoplay: bool) {
        let songs = songs.into_iter();
        self.items.reserve(songs.size_hint().0);
        for song in songs {
            self.items.push(Entry { seq: self.next_seq, song: song.into(), autoplay });
            self.next_seq += 1;
            self.autoplay += autoplay as usize;
        }
    }

    /// Inserts (not Autoplay) songs at slot `at` with unshuffled places from `first_seq` on;
    /// every slot at or after that place moves up.
    fn splice_at(&mut self, at: usize, first_seq: u64, songs: Vec<Arc<Song>>) {
        let k = songs.len() as u64;
        if k == 0 {
            return;
        }
        for e in &mut self.items {
            if e.seq >= first_seq {
                e.seq += k;
            }
        }
        self.next_seq += k;
        let new = songs.into_iter().enumerate().map(|(i, song)| Entry { seq: first_seq + i as u64, song, autoplay: false });
        self.items.splice(at..at, new);
    }

    /// The slot of the first Autoplay song after the current one (from the start when nothing
    /// is current).
    fn next_autoplay(&self) -> Option<usize> {
        if self.autoplay == 0 {
            return None;
        }
        let from = self.pos.map_or(0, |p| p + 1).min(self.items.len());
        self.items[from..].iter().position(|e| e.autoplay).map(|i| from + i)
    }

    /// The slot of the first Autoplay song in play order (where the queue view puts its header).
    pub fn autoplay_start(&self) -> Option<usize> {
        if self.autoplay == 0 {
            return None;
        }
        self.items.iter().position(|e| e.autoplay)
    }

    /// Whether any song in the queue came from Autoplay.
    pub fn has_autoplay(&self) -> bool {
        self.autoplay > 0
    }

    /// Drops the Autoplay songs after the current one (Autoplay was turned off); how many went.
    pub fn remove_upcoming_autoplay(&mut self) -> usize {
        let Some(from) = self.next_autoplay() else { return 0 };
        let before = self.items.len();
        let mut i = 0;
        self.items.retain(|e| {
            let keep = i < from || !e.autoplay;
            i += 1;
            keep
        });
        let gone = before - self.items.len();
        self.autoplay -= gone;
        gone
    }

    /// Appends the rest of the list the queue was started from: with shuffle on it is shuffled in
    /// with everything still to come.
    pub fn extend_list<S: Into<Arc<Song>>>(&mut self, songs: impl IntoIterator<Item = S>, rng: &mut Rng) {
        self.add(songs);
        if self.shuffle {
            let from = self.pos.map_or(0, |p| p + 1);
            if self.items.len() > from + 1 {
                rng.shuffle(&mut self.items[from..]);
            }
        }
    }

    /// Inserts right after the current song (at the front when nothing is current), in play order
    /// and in the unshuffled order.
    pub fn insert_next<S: Into<Arc<Song>>>(&mut self, songs: impl IntoIterator<Item = S>) {
        let songs: Vec<Arc<Song>> = songs.into_iter().map(Into::into).collect();
        let (at, first_seq) = match self.pos.and_then(|p| self.items.get(p).map(|e| (p, e.seq))) {
            Some((p, seq)) => (p + 1, seq + 1),
            None => (0, 0),
        };
        self.splice_at(at, first_seq, songs);
    }

    /// Removes a slot that is not the current one.
    pub fn remove(&mut self, i: usize) -> bool {
        if i >= self.items.len() || Some(i) == self.pos {
            return false;
        }
        let gone = self.items.remove(i);
        self.autoplay -= gone.autoplay as usize;
        if let Some(p) = self.pos.as_mut() {
            if i < *p {
                *p -= 1;
            }
        }
        true
    }

    pub fn jump(&mut self, i: usize) -> bool {
        if i < self.items.len() {
            self.pos = Some(i);
            true
        } else {
            false
        }
    }

    /// The slot that plays after the current one: `auto` is true when the current song ended by
    /// itself (repeat one replays it then; a manual skip always moves on).
    pub fn next_index(&self, auto: bool) -> Option<usize> {
        let len = self.items.len();
        if len == 0 {
            return None;
        }
        match self.pos {
            None => Some(0),
            Some(p) if auto && self.repeat == Repeat::One => Some(p),
            Some(p) if p + 1 < len => Some(p + 1),
            Some(_) if self.repeat == Repeat::All => Some(0),
            Some(_) => None,
        }
    }

    pub fn prev_index(&self) -> Option<usize> {
        match self.pos {
            Some(p) if p > 0 => Some(p - 1),
            Some(_) if self.repeat == Repeat::All && !self.items.is_empty() => Some(self.items.len() - 1),
            _ => None,
        }
    }

    /// Moves to the next slot; false at the end of the queue (the position stays).
    pub fn advance(&mut self, auto: bool) -> bool {
        match self.next_index(auto) {
            Some(i) => {
                self.pos = Some(i);
                true
            }
            None => false,
        }
    }

    pub fn retreat(&mut self) -> bool {
        match self.prev_index() {
            Some(i) => {
                self.pos = Some(i);
                true
            }
            None => false,
        }
    }

    /// Shuffle on: the current song moves to the front and everything else is shuffled behind it
    /// (Autoplay songs stay last). Shuffle off: back to the unshuffled order, still on the same song.
    pub fn set_shuffle(&mut self, on: bool, rng: &mut Rng) {
        if on == self.shuffle {
            return;
        }
        self.shuffle = on;
        if on {
            let rest = match self.pos {
                Some(p) => {
                    self.items.swap(0, p);
                    self.pos = Some(0);
                    1
                }
                None => 0,
            };
            if self.items.len() > rest + 1 {
                rng.shuffle(&mut self.items[rest..]);
                if self.autoplay > 0 {
                    // Stable: the user's songs, still shuffled, then Autoplay's.
                    self.items[rest..].sort_by_key(|e| e.autoplay);
                }
            }
        } else {
            let current = self.pos.and_then(|p| self.items.get(p)).map(|e| e.seq);
            // Sort small keys, then move each (large) entry once.
            let mut order: Vec<(u64, u32)> = self.items.iter().enumerate().map(|(i, e)| (e.seq, i as u32)).collect();
            order.sort_unstable();
            let mut old: Vec<Option<Entry>> = std::mem::take(&mut self.items).into_iter().map(Some).collect();
            self.items = order.iter().filter_map(|&(_, i)| old[i as usize].take()).collect();
            self.pos = current.and_then(|seq| self.items.binary_search_by_key(&seq, |e| e.seq).ok());
        }
    }

    /// Catalogue ids of up to `n` songs that would play after the current one, following repeat
    /// all around the end. The current slot itself is never included.
    pub fn upcoming_ids(&self, n: usize) -> Vec<String> {
        let len = self.items.len();
        let mut out = Vec::with_capacity(n);
        let (start, skip) = match self.pos {
            Some(p) => (p + 1, Some(p)),
            None => (0, None),
        };
        for k in 0..len {
            if out.len() == n {
                break;
            }
            let mut i = start + k;
            if i >= len {
                if self.repeat != Repeat::All {
                    break;
                }
                i -= len;
            }
            if Some(i) == skip {
                break;
            }
            if let Some(id) = &self.items[i].song.catalog_id {
                out.push(id.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn songs(n: usize) -> Vec<Song> {
        (0..n).map(|i| Song { catalog_id: Some(format!("{i}")), name: format!("s{i}"), ..Song::default() }).collect()
    }

    fn ids(q: &Queue) -> Vec<String> {
        q.entries().iter().map(|e| e.song.catalog_id.clone().unwrap()).collect()
    }

    fn cur(q: &Queue) -> String {
        q.current().unwrap().catalog_id.clone().unwrap()
    }

    #[test]
    fn next_previous_and_the_end_of_the_queue() {
        let mut rng = Rng::new(1);
        let mut q = Queue::default();
        q.replace(songs(3), &mut rng);
        assert_eq!(cur(&q), "0");
        assert!(q.advance(false));
        assert!(q.advance(false));
        assert_eq!(cur(&q), "2");
        assert!(!q.advance(false), "repeat off stops at the end");
        assert!(!q.advance(true));
        assert_eq!(cur(&q), "2");
        assert!(q.retreat());
        assert_eq!(cur(&q), "1");
        assert!(q.retreat());
        assert!(!q.retreat(), "nothing before the first song with repeat off");
    }

    #[test]
    fn repeat_all_wraps_and_repeat_one_replays_only_on_auto_advance() {
        let mut rng = Rng::new(1);
        let mut q = Queue::default();
        q.replace(songs(3), &mut rng);
        assert_eq!(q.cycle_repeat(), Repeat::All);
        q.jump(2);
        assert!(q.advance(false));
        assert_eq!(cur(&q), "0");
        assert!(q.retreat());
        assert_eq!(cur(&q), "2");
        assert_eq!(q.cycle_repeat(), Repeat::One);
        assert!(q.advance(true));
        assert_eq!(cur(&q), "2", "repeat one replays the song when it ends");
        assert!(!q.advance(false), "a manual skip moves on; past the end with repeat one stops");
        q.jump(0);
        assert!(q.advance(false));
        assert_eq!(cur(&q), "1");
        assert_eq!(q.cycle_repeat(), Repeat::Off);
    }

    #[test]
    fn shuffle_keeps_the_current_song_first_and_unshuffle_restores_order() {
        let mut rng = Rng::new(42);
        let mut q = Queue::default();
        q.replace(songs(50), &mut rng);
        q.jump(17);
        q.set_shuffle(true, &mut rng);
        assert_eq!(q.pos(), Some(0));
        assert_eq!(cur(&q), "17");
        let shuffled = ids(&q);
        let in_order: Vec<String> = (0..50).filter(|&i| i != 17).map(|i| i.to_string()).collect();
        assert_ne!(shuffled[1..], in_order[..], "the rest is shuffled");
        let mut sorted = shuffled.clone();
        sorted.sort();
        let mut all: Vec<String> = (0..50).map(|i| i.to_string()).collect();
        all.sort();
        assert_eq!(sorted, all, "shuffle is a permutation");
        q.advance(false);
        let now = cur(&q);
        q.set_shuffle(false, &mut rng);
        assert_eq!(ids(&q), (0..50).map(|i| i.to_string()).collect::<Vec<_>>());
        assert_eq!(cur(&q), now, "unshuffle stays on the playing song");
    }

    #[test]
    fn replace_with_shuffle_on_keeps_the_chosen_song_first() {
        let mut rng = Rng::new(3);
        let mut q = Queue::default();
        q.set_shuffle(true, &mut rng);
        q.replace(songs(20), &mut rng);
        assert_eq!(cur(&q), "0");
        assert_eq!(q.pos(), Some(0));
        assert_ne!(ids(&q), (0..20).map(|i| i.to_string()).collect::<Vec<_>>());
    }

    #[test]
    fn insert_next_and_add_keep_both_orders() {
        let mut rng = Rng::new(9);
        let mut q = Queue::default();
        q.replace(songs(4), &mut rng);
        q.jump(1);
        q.insert_next(vec![Song { catalog_id: Some("n".into()), ..Song::default() }]);
        q.add(vec![Song { catalog_id: Some("e".into()), ..Song::default() }]);
        assert_eq!(ids(&q), ["0", "1", "n", "2", "3", "e"]);
        q.set_shuffle(true, &mut rng);
        q.insert_next(vec![Song { catalog_id: Some("m".into()), ..Song::default() }]);
        assert_eq!(ids(&q)[..2], ["1".to_string(), "m".to_string()]);
        q.set_shuffle(false, &mut rng);
        assert_eq!(ids(&q), ["0", "1", "m", "n", "2", "3", "e"]);
        assert_eq!(cur(&q), "1");
    }

    #[test]
    fn remove_never_drops_the_current_song() {
        let mut rng = Rng::new(9);
        let mut q = Queue::default();
        q.replace(songs(4), &mut rng);
        q.jump(2);
        assert!(!q.remove(2));
        assert!(q.remove(0));
        assert_eq!(cur(&q), "2");
        assert_eq!(q.pos(), Some(1));
    }

    #[test]
    fn a_50k_queue_shuffles_inserts_and_unshuffles_within_budget() {
        let big = songs(50_000);
        let extra = songs(10);
        let mut rng = Rng::new(5);
        let mut q = Queue::default();
        let t = std::time::Instant::now();
        q.replace(big, &mut rng);
        q.jump(25_000);
        q.set_shuffle(true, &mut rng);
        for s in extra {
            q.insert_next(vec![s]);
        }
        assert_eq!(q.upcoming_ids(2).len(), 2);
        q.set_shuffle(false, &mut rng);
        let took = t.elapsed();
        assert_eq!(cur(&q), "25000");
        assert_eq!(q.len(), 50_010);
        assert_eq!(q.get(25_001).unwrap().catalog_id.as_deref(), Some("9"), "the last play-next comes first");
        assert!(took < std::time::Duration::from_millis(60), "50k queue operations took {took:?}");
    }

    #[test]
    fn upcoming_ids_follow_repeat() {
        let mut rng = Rng::new(9);
        let mut q = Queue::default();
        q.replace(songs(3), &mut rng);
        assert_eq!(q.upcoming_ids(2), ["1", "2"]);
        q.jump(2);
        assert!(q.upcoming_ids(2).is_empty());
        q.cycle_repeat();
        assert_eq!(q.upcoming_ids(2), ["0", "1"]);
        q.replace(songs(1), &mut rng);
        assert!(q.upcoming_ids(2).is_empty(), "never prefetches the playing song itself");
    }

    fn named(ids: &[&str]) -> Vec<Song> {
        ids.iter().map(|id| Song { catalog_id: Some(id.to_string()), ..Song::default() }).collect()
    }

    fn autoplay_flags(q: &Queue) -> Vec<bool> {
        q.entries().iter().map(|e| e.autoplay).collect()
    }

    #[test]
    fn autoplay_songs_follow_the_queue_and_the_users_songs_go_before_them() {
        let mut rng = Rng::new(4);
        let mut q = Queue::default();
        q.replace(songs(3), &mut rng);
        q.jump(2);
        assert_eq!(q.autoplay_start(), None);
        assert!(!q.has_autoplay());
        q.add_autoplay(named(&["x", "y"]));
        assert_eq!(ids(&q), ["0", "1", "2", "x", "y"]);
        assert_eq!(autoplay_flags(&q), [false, false, false, true, true]);
        assert_eq!(q.autoplay_start(), Some(3));
        assert_eq!(q.upcoming_ids(2), ["x", "y"], "prefetched like any queued song");
        // `a` (and remote Enqueue) still adds after everything the user chose.
        q.add(named(&["u"]));
        assert_eq!(ids(&q), ["0", "1", "2", "u", "x", "y"]);
        assert_eq!(q.autoplay_start(), Some(4));
        q.insert_next(named(&["n"]));
        assert_eq!(ids(&q), ["0", "1", "2", "n", "u", "x", "y"]);
        // The unshuffled order agrees: shuffling and unshuffling keeps the same list.
        q.set_shuffle(true, &mut rng);
        assert_eq!(cur(&q), "2");
        assert_eq!(autoplay_flags(&q)[5..], [true, true], "Autoplay songs stay last when shuffled");
        q.set_shuffle(false, &mut rng);
        assert_eq!(ids(&q), ["0", "1", "2", "n", "u", "x", "y"]);
        // Playing into the Autoplay songs, a song added goes after the playing one.
        assert!(q.advance(false) && q.advance(false) && q.advance(false));
        assert_eq!(cur(&q), "x");
        q.add(named(&["v"]));
        assert_eq!(ids(&q), ["0", "1", "2", "n", "u", "x", "v", "y"]);
        // Turning Autoplay off drops only the ones still to come.
        assert_eq!(q.remove_upcoming_autoplay(), 1);
        assert_eq!(ids(&q), ["0", "1", "2", "n", "u", "x", "v"]);
        assert_eq!(cur(&q), "x");
        assert!(q.has_autoplay(), "the playing one stays");
        assert!(q.remove(0));
        assert_eq!(q.autoplay_start(), Some(4));
        // A new list leaves no Autoplay songs behind.
        q.replace(songs(2), &mut rng);
        assert!(!q.has_autoplay());
        assert_eq!(q.autoplay_start(), None);
        q.add(named(&["z"]));
        assert_eq!(ids(&q), ["0", "1", "z"]);
    }

    #[test]
    fn shuffle_with_nothing_current_keeps_autoplay_songs_last_too() {
        let mut rng = Rng::new(8);
        let mut q = Queue::default();
        q.add(songs(10));
        q.add_autoplay(named(&["x", "y", "w"]));
        q.set_shuffle(true, &mut rng);
        assert_eq!(autoplay_flags(&q)[..10], [false; 10]);
        assert_eq!(autoplay_flags(&q)[10..], [true; 3]);
        q.set_shuffle(false, &mut rng);
        let want: Vec<String> = (0..10).map(|i| i.to_string()).chain(["x", "y", "w"].map(String::from)).collect();
        assert_eq!(ids(&q), want);
    }
}
