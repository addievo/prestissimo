//! Results from background work (library sync, lyrics) delivered to the UI loop.
//!
//! A [`Notifier`] lives on the background threads: each [`Notifier::send`] queues an [`Update`]
//! and wakes the loop through the same waker the engine link uses, so the loop stays
//! event-driven (no polling timer for background work). The app drains its [`Inbox`] once per
//! loop pass ([`crate::App::poll_inbox`]).

use crate::engine::Waker;
use prestissimo_apple::LyricLine;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub enum Update {
    /// The library changed (a sync committed): lists reload; the message goes to the status line.
    LibraryChanged(String),
    /// Lyrics for a song; empty when it has none.
    Lyrics { catalog_id: String, lines: Vec<LyricLine> },
    /// A status line message (sync progress, a background failure).
    Status(String),
    /// A library sync could not be done (not signed in, offline, the library unreadable): the
    /// message goes to the status line, and Settings' Sync now is ready again.
    SyncFailed(String),
    /// Apple Music's answer to a search query (answer to the app's catalogue search): Top
    /// Results and every kind it found, in one message (SEARCH track).
    CatalogResults { query: String, found: crate::online::Found },
    /// The catalogue search for `query` failed (offline, throttled); the message is short.
    CatalogFailed { query: String, message: String },
    /// The tracks of an Apple Music catalogue album the user opened from search (SEARCH ALBUMS
    /// track); `album_id` is its catalogue id. Empty when it could not be loaded.
    CatalogAlbumTracks { album_id: String, songs: Vec<prestissimo_apple::Song> },
    /// Songs Autoplay found to follow the queue when it runs out, seeded by the catalogue song
    /// `seed` (AUTOPLAY track). Empty when nothing could be found.
    AutoplaySongs { seed: String, songs: Vec<prestissimo_apple::Song> },
    /// A page of shelves arrived (PARITY UI track): Home, New, Radio, Charts, an artist, an
    /// album's extras, or a library list shown as a page. `key` names which ("home",
    /// "artist:<id>", "library:artists"...); an error is a short message.
    Page { key: String, page: Result<prestissimo_apple::browse::Page, String> },
    /// More songs for the algorithmic station being played (PARITY UI track).
    StationTracks { station_id: String, songs: Vec<prestissimo_apple::Song> },
    /// An action from the actions menu finished (PARITY ACTIONS track): a status line message,
    /// and whether the library changed (it is synced again).
    ActionDone { message: String, library_changed: bool },
    /// A song's rating, read for the actions menu or after rating it (PARITY ACTIONS track).
    SongRating { song_id: String, rating: prestissimo_apple::browse::Rating },
    /// Apple's sign-in window closed (see [`crate::signin`]).
    SignInFinished(crate::signin::Finished),
    /// A media key or the Windows media overlay (System Media Transport Controls).
    MediaKey(MediaKey),
    /// A remote-control request (from prestissimo-mcp over the control pipe); the answer goes to `reply`.
    Control { request: prestissimo_protocol::control::ControlRequest, reply: std::sync::mpsc::Sender<prestissimo_protocol::control::ControlResponse> },
    /// An answer from the settings worker (SETTINGS track): the account, the AI assistants, the
    /// update check, a copy or an open (see [`crate::settings`]).
    Settings(crate::app::settings::Outcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKey {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

type WakeSlot = Arc<Mutex<Option<Waker>>>;

#[derive(Clone)]
pub struct Notifier {
    tx: Sender<Update>,
    wake: WakeSlot,
}

impl Notifier {
    /// Queues an update and wakes the UI loop. Silently does nothing once the UI has exited.
    pub fn send(&self, update: Update) {
        if self.tx.send(update).is_ok() {
            if let Some(w) = self.wake.lock().ok().and_then(|g| g.clone()) {
                w();
            }
        }
    }
}

pub struct Inbox {
    rx: Receiver<Update>,
    wake: WakeSlot,
}

impl Inbox {
    /// Points the notifiers at the loop's waker (done by `run_app`).
    pub(crate) fn set_waker(&self, waker: Waker) {
        if let Ok(mut slot) = self.wake.lock() {
            *slot = Some(waker);
        }
    }
    pub(crate) fn try_recv(&self) -> Option<Update> {
        self.rx.try_recv().ok()
    }
}

/// A connected notifier (for background threads) and inbox (for the app).
pub fn inbox() -> (Notifier, Inbox) {
    let (tx, rx) = mpsc::channel();
    let wake: WakeSlot = Arc::new(Mutex::new(None));
    (Notifier { tx, wake: wake.clone() }, Inbox { rx, wake })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn send_queues_and_wakes_once_the_waker_is_set() {
        let (n, inbox) = inbox();
        n.send(Update::Status("before the loop".into())); // no waker yet: queued, no wake
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        inbox.set_waker(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        n.send(Update::LibraryChanged("synced".into()));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(matches!(inbox.try_recv(), Some(Update::Status(_))));
        assert!(matches!(inbox.try_recv(), Some(Update::LibraryChanged(_))));
        assert!(inbox.try_recv().is_none());
        drop(inbox);
        n.send(Update::Status("after the UI exited".into())); // must not panic
    }
}
