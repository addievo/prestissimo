//! `prestissimo-engine serve`: the long-running engine the TUI drives over stdin/stdout (prestissimo_protocol).
//!
//! One thread owns the tracks and answers commands. It sleeps on a single channel: commands,
//! finished preparations and pipeline events all wake it at once, and its only timers are the
//! 4 Hz position report while playing and the idle exit. Network work (stream lookup, license,
//! first bytes) runs on worker threads, so a Play for a prefetched track needs no round trip.
//!
//! While a track plays, the next one (the first id of the last Prefetch) is built paused with
//! preload, so skipping to it is just "start", and when a track ends the engine starts it at
//! once without waiting for the TUI (near-gapless).
//!
//! Warm: Windows pays a protected-path warm-up of seconds on the first protected pipeline of a
//! process. A Warm command runs one at volume 0 until it plays, then tears it down; the warmth
//! stays with the process, so the first real Play skips it.
//!
//! The process exits after `PRESTISSIMO_ENGINE_IDLE_SECS` (default 600) with nothing playing: Windows'
//! PlayReady stack keeps a display-polling watchdog thread alive for as long as it lives, and
//! staying alive is what keeps the engine warm. The TUI warms a new engine on the next key.
//!
//! It also exits after a fatal error (see crate::fatal: Apple refused the sign-in token, none is
//! set up, or PlayReady is not available), which it reports first: no song can play, and a fresh
//! engine reads the token again once the user has fixed it.
//!
//! Every exit says `Exiting` before it tears anything down, and the teardown runs under a time
//! limit ([`TEARDOWN_LIMIT`]): a protected Media Engine's shutdown is a synchronous call that can
//! block, and neither the report nor the exit may wait on it for ever.

use crate::apple::Client;
use crate::drm::Drm;
use crate::fatal::{fatal_of, forget_dev_token, playready_unavailable, start_client, user_token_present, Fatal};
use crate::meter;
use crate::outbox::Outbox;
use crate::player::{is_no_license, load_seed, prepare, retire, save_seed, Prepared, Track, TrackEvent, Waker};
use prestissimo_protocol::{decode, Command, Event};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Prepared tracks older than this are dropped (Apple asks for license renewal after ~13 min).
const PREPARED_TTL: Duration = Duration::from_secs(600);
const MAX_PREFETCH_WORKERS: usize = 3;
/// Position report cadence while playing; `PRESTISSIMO_POSITION_MS` overrides it (benchmarks use 10).
const POSITION_EVERY_DEFAULT_MS: u64 = 250;
const DEVICE_RECHECK: Duration = Duration::from_secs(2);
/// A Play for the track the engine just advanced to by itself is the TUI's own auto-advance
/// arriving late: it is not a restart.
const AUTO_ADVANCE_GRACE: Duration = Duration::from_secs(3);
/// A prefetch that failed (an id that is unavailable, a network error) is not retried for this
/// long: without it a bad id in the wanted set was retried on every loop pass.
const FAILED_BACKOFF: Duration = Duration::from_secs(60);
/// A newly wanted song is prepared only once it has stayed wanted this long: the TUI sends the
/// song under the cursor, and scrolling through a list must not fire a license request per row.
const DWELL: Duration = Duration::from_millis(400);
/// Prepared songs no longer wanted are kept this long (at most `KEEP_PREPARED` of them), so moving
/// the cursor back and forth does not throw finished work away.
const KEEP_UNWANTED: Duration = Duration::from_secs(60);
const KEEP_PREPARED: usize = 10;
/// A warm-up (from the Warm command, or the seed) not done by then is given up: one stuck
/// waiting for a song that never prepares, for speakers, or for a pipeline that never reports
/// kept the engine from idling out at all.
const WARM_LIMIT: Duration = Duration::from_secs(60);
/// How long the teardown after `Exiting` may take before the process exits anyway (the link
/// kills an engine that outstays its `Exiting` a little later still).
const TEARDOWN_LIMIT: Duration = Duration::from_secs(3);

/// What the control loop waits for besides messages. Each is set only while it can change
/// anything, so with none set the loop sleeps until a message arrives (no polling).
#[derive(Debug, Default, PartialEq)]
struct Timers {
    /// The next position report, while a track plays.
    position: Option<Instant>,
    /// The next output-device check, while a Play waits for speakers with its song prepared.
    device: Option<Instant>,
    /// The end of the first dwell still running for a wanted song that needs preparing.
    dwell: Option<Instant>,
    /// A warm-up's time limit.
    warm: Option<Instant>,
    /// The idle exit, while nothing keeps the engine busy.
    idle: Option<Instant>,
}

impl Timers {
    /// The loop's timers as of `now`: `waiting` is Some(whether it waits for speakers, see
    /// [`waits_for_speakers`]) while a Play waits, `dwell_ends` are the dwell ends of wanted
    /// songs that still need preparing, `warming_since` when the running warm-up was asked for,
    /// and `busy` whether anything keeps the engine from idling out. A Play waiting for its
    /// song's preparation gets no timer (the finished preparation wakes the loop), and the idle
    /// exit none while busy: either, past due, made the loop spin.
    #[allow(clippy::too_many_arguments)]
    fn at(
        now: Instant,
        playing: bool,
        next_position: Instant,
        waiting: Option<bool>,
        last_device_check: Instant,
        dwell_ends: impl Iterator<Item = Instant>,
        warming_since: Option<Instant>,
        busy: bool,
        idle_at: Instant,
    ) -> Timers {
        Timers {
            position: playing.then_some(next_position),
            device: (waiting == Some(true)).then_some(last_device_check + DEVICE_RECHECK),
            dwell: dwell_ends.filter(|due| *due > now).min(),
            warm: warming_since.map(|since| since + WARM_LIMIT),
            idle: (!busy).then_some(idle_at),
        }
    }

    fn earliest(&self) -> Option<Instant> {
        [self.position, self.device, self.dwell, self.warm, self.idle].into_iter().flatten().min()
    }
}

/// Whether a waiting Play waits for speakers (the device check runs) rather than for its song's
/// preparation (which wakes the loop when done): once its song is prepared, and also when that
/// preparation went stale while it waited, so none is running. It is then prepared again only
/// once there are speakers: preparing asks Apple for a license, and speakers can stay away all
/// night.
fn waits_for_speakers(prepared: bool, inflight: bool) -> bool {
    prepared || !inflight
}

/// Whether the pre-built next track starts by itself as the current one goes: only after it
/// played to its end, and only while the next is still the first wanted song. After a failure
/// the app decides what plays: it shows the failed song stopped, and a song starting by itself
/// would play under it (and Space would then replace it with the failed one).
fn hands_over(end: Option<TrackEnd>, next: Option<&str>, first_wanted: Option<&str>) -> bool {
    end == Some(TrackEnd::Ended) && next.is_some() && next == first_wanted
}

/// How the playing track's events of one loop pass ended it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TrackEnd {
    /// It played to its end.
    Ended,
    /// It failed (a media error, or the rest of the song could not be downloaded).
    Failed,
}

/// Runs `f`, turning a panic into an error, so a worker always answers: a preparation that
/// never answered left its Play waiting for ever and kept the engine from idling out.
fn without_panics<T>(what: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("{what} failed unexpectedly (see the engine log)")))
}

/// Leaves once `Exiting` is out: `teardown` releases the tracks here, and should that hang, the
/// process exits after [`TEARDOWN_LIMIT`] anyway (so does the PlayReady watchdog thread, the CPU
/// cost the idle exit is for).
fn leave(out: Outbox, teardown: impl FnOnce()) -> Result<()> {
    let _ = std::thread::Builder::new().name("exit-deadline".into()).spawn(|| {
        std::thread::sleep(TEARDOWN_LIMIT);
        eprintln!("tearing down took over {} s: exiting anyway", TEARDOWN_LIMIT.as_secs());
        std::process::exit(0);
    });
    teardown();
    out.close(Duration::from_millis(500));
    Ok(())
}

/// Tells the app that no song can play, then exits (tearing down only after the report, so a
/// hang there cannot hold it back): a later Play starts a fresh engine, which reads the token (or
/// tries PlayReady) again. `cause` goes to the log only.
fn exit_fatal(out: Outbox, fatal: Fatal, cause: &anyhow::Error, teardown: impl FnOnce()) -> Result<()> {
    eprintln!("no song can play: {cause:#}");
    out.emit(Event::Error { catalog_id: None, message: fatal.to_string(), fatal: true });
    out.emit(Event::Exiting { reason: fatal.exit_reason() });
    leave(out, teardown)
}

/// The wanted ids to start preparing now, in order: not prepared, not in flight, not playing or
/// pre-built, not failed within [`FAILED_BACKOFF`], and only as many as free worker slots.
fn to_prefetch<'a>(
    wanted: &'a [String],
    dwelled: impl Fn(&str) -> bool,
    is_prepared: impl Fn(&str) -> bool,
    inflight: &HashSet<String>,
    live: &[&str],
    failed: &HashMap<String, Instant>,
    now: Instant,
    max_workers: usize,
) -> Vec<&'a String> {
    let free = max_workers.saturating_sub(inflight.len());
    wanted
        .iter()
        .filter(|id| dwelled(id) && !is_prepared(id) && !inflight.contains(*id) && !live.contains(&id.as_str()))
        .filter(|id| failed.get(*id).is_none_or(|at| now.duration_since(*at) >= FAILED_BACKOFF))
        .take(free)
        .collect()
}

enum Msg {
    Cmd(Command),
    Prepared(String, Result<Prepared>),
    /// A track has engine events to poll.
    Wake,
}

struct Pending {
    catalog_id: String,
    position: f64,
}

pub fn serve() -> Result<()> {
    let t0 = Instant::now();
    let started = std::time::SystemTime::now();
    let out = Outbox::new(std::io::stdout());
    prestissimo_media::win::ensure_com();
    // Apple (network) and Windows' DRM module (local, ~2 s) start side by side. Its first request
    // with the token is the storefront check: see start_client for what a failure there means.
    let client = std::thread::spawn(move || {
        start_client(
            Client::new,
            || {
                let overridden = std::env::var("PRESTISSIMO_DEV_TOKEN").is_ok_and(|t| !t.trim().is_empty());
                forget_dev_token(&crate::apple::cache_dir().join("dev-token.txt"), started, overridden)
            },
            || {
                let env = std::env::var("PRESTISSIMO_USER_TOKEN").ok();
                user_token_present(env.as_deref(), &crate::apple::config_dir().join("user-token.txt"))
            },
        )
    });
    let drm = match Drm::open() {
        Ok(drm) => Arc::new(drm),
        Err(e) => return exit_fatal(out, playready_unavailable(&e), &e, || {}),
    };
    let (tx, rx) = mpsc::channel::<Msg>();
    let waker: Waker = {
        let tx = std::sync::Mutex::new(tx.clone());
        Arc::new(move || {
            if let Ok(tx) = tx.lock() {
                let _ = tx.send(Msg::Wake);
            }
        })
    };
    // Warm from the seed at once: no network, no license, side by side with the Apple client.
    let mut warm_track: Option<Track> = load_seed(&drm).and_then(|p| {
        Track::start(None, &drm, p, 0.0, 0.0, true, Some(waker.clone()))
            .map_err(|e| eprintln!("seed warm-up failed to start: {e:#}"))
            .ok()
    });
    let mut warming: Option<(String, Instant)> = warm_track.as_ref().map(|_| ("seed".to_string(), Instant::now()));
    let client = match client.join().map_err(|_| anyhow::anyhow!("the Apple client thread panicked"))? {
        Ok(client) => client,
        Err(e) => {
            if let Some(f) = fatal_of(&e).cloned() {
                return exit_fatal(out, f, &e, move || drop(warm_track));
            }
            // About this start only (no network, say): the app hears why, and may try again.
            eprintln!("starting failed: {e:#}");
            let why = crate::apple::clip(&format!("{e:#}"), 160);
            out.emit(Event::Exiting { reason: format!("it could not start: {why}") });
            return leave(out, move || drop(warm_track));
        }
    };
    out.emit(Event::Ready { startup_ms: t0.elapsed().as_millis() as u64 });
    let position_every = Duration::from_millis(
        std::env::var("PRESTISSIMO_POSITION_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(POSITION_EVERY_DEFAULT_MS).max(5),
    );
    let idle_limit = Duration::from_secs(
        std::env::var("PRESTISSIMO_ENGINE_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(600),
    );
    {
        let tx = tx.clone();
        std::thread::Builder::new().name("stdin".into()).spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                // Some writers (PowerShell's redirected stdin) open with a UTF-8 byte-order mark.
                let line = line.trim_start_matches('\u{feff}').trim();
                if line.is_empty() {
                    continue;
                }
                match decode::<Command>(line) {
                    Ok(c) => {
                        if tx.send(Msg::Cmd(c)).is_err() {
                            return;
                        }
                    }
                    Err(e) => eprintln!("bad command line ({e}): {line}"),
                }
            }
            // The TUI went away: shut down.
            let _ = tx.send(Msg::Cmd(Command::Shutdown));
        })?;
    }
    let spawn_prepare = |id: String, position: f64| {
        let (client, drm, tx) = (client.clone(), drm.clone(), tx.clone());
        std::thread::spawn(move || {
            prestissimo_media::win::ensure_com();
            // Live stations and radio episodes (`ra.` ids) come through the radio path.
            let r = without_panics(&format!("preparing {id}"), || {
                if crate::apple::radio::is_radio_id(&id) {
                    crate::radio::prepare(&client, &drm, &id, position)
                } else {
                    prepare(&client, &drm, &id, position)
                }
            });
            let _ = tx.send(Msg::Prepared(id, r));
        });
    };

    let mut track: Option<Track> = None;
    // The next track, built paused with preload while `track` plays.
    let mut next: Option<Track> = None;
    let mut prepared: HashMap<String, Prepared> = HashMap::new();
    let mut inflight: HashSet<String> = HashSet::new();
    let mut wanted: Vec<String> = Vec::new();
    // When each wanted id first became wanted (for the dwell).
    let mut wanted_since: HashMap<String, Instant> = HashMap::new();
    let mut pending: Option<Pending> = None;
    let mut volume = 1.0f64;
    let mut last_active = Instant::now();
    let mut next_position = Instant::now();
    let mut last_device_check = Instant::now() - DEVICE_RECHECK;
    let mut announced_no_output = false;
    let mut play_asked = Instant::now();
    let mut auto_advanced: Option<(String, Instant)> = None;
    let mut failed: HashMap<String, Instant> = HashMap::new();
    // Warm-up: the song being warmed (and when it was asked for), its silent pipeline, and
    // whether this process is warm already.
    let mut warm = false;
    // A Warm the app asked for while the seed warm-up ran: answered when the seed is done.
    let mut warm_asked: Option<String> = None;

    loop {
        // Sleep until a message or the earliest timer (see Timers::at).
        let playing = track.as_ref().is_some_and(|t| t.is_playing());
        let now = Instant::now();
        let busy = playing || pending.is_some() || !inflight.is_empty() || warming.is_some();
        let timers = Timers::at(
            now,
            playing,
            next_position,
            pending
                .as_ref()
                .map(|p| waits_for_speakers(prepared.contains_key(&p.catalog_id), inflight.contains(&p.catalog_id))),
            last_device_check,
            wanted_since
                .iter()
                .filter(|(id, _)| !prepared.contains_key(*id) && !inflight.contains(*id))
                .map(|(_, since)| *since + DWELL),
            warming.as_ref().map(|(_, asked)| *asked),
            busy,
            last_active + idle_limit,
        );
        let msg = match timers.earliest() {
            Some(due) => match rx.recv_timeout(due.saturating_duration_since(now)) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => Some(Msg::Cmd(Command::Shutdown)),
            },
            None => Some(rx.recv().unwrap_or(Msg::Cmd(Command::Shutdown))),
        };

        match msg {
            Some(Msg::Cmd(cmd)) => {
                last_active = Instant::now();
                match cmd {
                    Command::Play { catalog_id, position } => {
                        // The user's choice wins over any warm-up. Playing the very song being
                        // warmed adopts its pipeline (real volume, from 0:00); any other song
                        // tears the warm-up down off this thread and its own pipeline finishes
                        // warming the protected path.
                        let position = position.unwrap_or(0.0).max(0.0);
                        // A seed warm-up (silent, no license: it can never become the user's
                        // song) keeps warming the path alongside the song's preparation and
                        // retires itself; a licensed warm-up is adopted or torn down.
                        let seed_warming = warm_track.as_ref().is_some_and(|w| w.catalog_id == "seed");
                        if !seed_warming {
                            warming = None;
                        }
                        let adopt = warm_track.as_ref().is_some_and(|w| w.catalog_id == catalog_id) && position < 1.0;
                        if adopt {
                            if let Some(old) = track.take() {
                                retire(old);
                            }
                            out.emit(Event::Loading { catalog_id: catalog_id.clone() });
                            play_asked = Instant::now();
                            let mut w = warm_track.take().expect("checked above");
                            let _ = w.set_volume(volume);
                            let _ = w.seek(0.0);
                            if !w.is_playing() {
                                let _ = w.resume();
                            }
                            track = Some(w);
                            pending = None;
                            continue;
                        }
                        if !seed_warming {
                            if let Some(w) = warm_track.take() {
                                retire(w);
                            }
                        }
                        let just_advanced = auto_advanced
                            .as_ref()
                            .is_some_and(|(id, at)| id == &catalog_id && at.elapsed() < AUTO_ADVANCE_GRACE);
                        let is_current = track.as_ref().is_some_and(|t| t.catalog_id == catalog_id);
                        if just_advanced && is_current && position < 1.0 {
                            // The TUI's auto-advance for the track we already started: keep it,
                            // playing (a Pause in between is undone by this Play, which would
                            // otherwise get no answer at all).
                            auto_advanced = None;
                            if let Some(t) = track.as_mut().filter(|t| !t.is_playing()) {
                                if let Err(e) = t.resume() {
                                    out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("resume: {e:#}"), fatal: false });
                                }
                            }
                        } else if next.as_ref().is_some_and(|n| n.catalog_id == catalog_id) && position < 1.0 {
                            // Skipping to the pre-built next track: just start it.
                            out.emit(Event::Loading { catalog_id: catalog_id.clone() });
                            play_asked = Instant::now();
                            // Start the new track first; the old one is silenced and torn down
                            // off this thread (its shutdown can block for half a second).
                            let old = track.take();
                            if let Some(o) = &old {
                                let _ = o.set_volume(0.0);
                            }
                            track = next.take();
                            let resumed = track.as_mut().map_or(Ok(()), |t| t.resume());
                            if let Some(o) = old {
                                retire(o);
                            }
                            if let Err(e) = resumed {
                                out.emit(Event::Error { catalog_id: Some(catalog_id), message: format!("{e:#}"), fatal: false });
                                track = None;
                            }
                            pending = None;
                        } else {
                            if let Some(t) = track.take() {
                                retire(t); // stop what was playing, without waiting for its teardown
                            }
                            out.emit(Event::Loading { catalog_id: catalog_id.clone() });
                            play_asked = Instant::now();
                            // A preparation past its time is not used (its license may lapse).
                            if prepared.get(&catalog_id).is_some_and(|p| p.prepared_at.elapsed() >= PREPARED_TTL) {
                                prepared.remove(&catalog_id);
                            }
                            if !prepared.contains_key(&catalog_id) && !inflight.contains(&catalog_id) {
                                inflight.insert(catalog_id.clone());
                                spawn_prepare(catalog_id.clone(), position);
                            }
                            pending = Some(Pending { catalog_id, position });
                            announced_no_output = false;
                            last_device_check = Instant::now() - DEVICE_RECHECK;
                        }
                    }
                    Command::Pause => {
                        if let Some(t) = track.as_mut() {
                            match t.pause() {
                                Ok(()) => out.emit(Event::Paused { catalog_id: t.catalog_id.clone(), position: t.position() }),
                                Err(e) => out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("pause: {e:#}"), fatal: false }),
                            }
                        }
                    }
                    Command::Resume => {
                        if let Some(t) = track.as_mut() {
                            if let Err(e) = t.resume() {
                                out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("resume: {e:#}"), fatal: false });
                            }
                        }
                    }
                    Command::Seek { position } => {
                        if let Some(t) = track.as_ref() {
                            if let Err(e) = t.seek(position) {
                                out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("seek: {e:#}"), fatal: false });
                            }
                        }
                    }
                    Command::SetVolume { volume: v } => {
                        volume = v.clamp(0.0, 1.0);
                        for t in track.iter().chain(next.iter()) {
                            let _ = t.set_volume(volume);
                        }
                    }
                    Command::Stop => {
                        if let Some(t) = track.take() {
                            retire(t);
                        }
                        pending = None;
                    }
                    Command::Prefetch { catalog_ids } => {
                        // Radio is prepared on Play only: a live window moves on, and a prepared
                        // one would start behind it.
                        wanted = catalog_ids.into_iter().filter(|id| !crate::apple::radio::is_radio_id(id)).collect();
                        let now = Instant::now();
                        wanted_since.retain(|id, _| wanted.contains(id));
                        for id in &wanted {
                            wanted_since.entry(id.clone()).or_insert(now);
                        }
                        if next.as_ref().is_some_and(|n| wanted.first() != Some(&n.catalog_id)) {
                            // No longer first: torn down off this thread (a teardown can block).
                            if let Some(n) = next.take() {
                                retire(n);
                            }
                        }
                    }
                    // Radio is never warmed (as never prefetched): warming would license its
                    // stream and start it, muted, without the user asking.
                    Command::Warm { catalog_id } if crate::apple::radio::is_radio_id(&catalog_id) => {}
                    Command::Warm { catalog_id } => {
                        if warm {
                            out.emit(Event::Warmed { catalog_id, ms: 0 });
                        } else if warming.as_ref().is_some_and(|(id, _)| id == "seed") {
                            warm_asked = Some(catalog_id);
                        } else if warming.is_none() && track.is_none() && pending.is_none() {
                            if !prepared.contains_key(&catalog_id) && !inflight.contains(&catalog_id) {
                                inflight.insert(catalog_id.clone());
                                spawn_prepare(catalog_id.clone(), 0.0);
                            }
                            warming = Some((catalog_id, Instant::now()));
                        }
                    }
                    Command::Shutdown => {
                        // Silence first: the app is gone (or quitting), and tearing a protected
                        // pipeline down can take a while. Muting is immediate.
                        for t in [&track, &next, &warm_track].into_iter().flatten() {
                            let _ = t.set_volume(0.0);
                        }
                        out.emit(Event::Exiting { reason: "shutdown".into() });
                        return leave(out, move || drop((track, next, warm_track)));
                    }
                }
            }
            Some(Msg::Prepared(id, r)) => {
                inflight.remove(&id);
                match r {
                    Ok(p) => {
                        failed.remove(&id);
                        save_seed(&p);
                        eprintln!("prepared {id}: lookup {} ms, license {} ms, bytes {} ms", p.lookup_ms, p.license_ms, p.bytes_ms);
                        if !pending.as_ref().is_some_and(|q| q.catalog_id == id) {
                            out.emit(Event::Prefetched { catalog_id: id.clone() });
                        }
                        prepared.insert(id, p);
                    }
                    Err(e) => {
                        failed.insert(id.clone(), Instant::now());
                        // Whatever the song: no song can play now (a Play, a prefetch or a
                        // warm-up found it out alike).
                        if let Some(f) = fatal_of(&e).cloned() {
                            return exit_fatal(out, f, &e, move || drop((track, next, warm_track)));
                        }
                        // A warm-up whose song cannot be prepared is over (it used to keep the
                        // engine from ever idling out).
                        if warming.as_ref().is_some_and(|(w, _)| *w == id) {
                            eprintln!("warm-up {id} failed: {e:#}");
                            warming = None;
                        }
                        if pending.as_ref().is_some_and(|q| q.catalog_id == id) {
                            pending = None;
                            out.emit(Event::Error { catalog_id: Some(id), message: format!("{e:#}"), fatal: false });
                        } else {
                            eprintln!("prefetch {id} failed: {e:#}");
                        }
                    }
                }
            }
            Some(Msg::Wake) | None => {}
        }

        // Warm-up: once its song is prepared, play it for a moment at volume 0.
        if warm_track.is_none() && track.is_none() && pending.is_none() {
            if let Some((id, _)) = warming.as_ref().filter(|(id, _)| prepared.contains_key(id)) {
                if meter::output_available() {
                    let prep = prepared.remove(id).expect("checked above");
                    match Track::start(Some(&client), &drm, prep, 0.0, 0.0, true, Some(waker.clone())) {
                        Ok(t) => warm_track = Some(t),
                        Err(e) => {
                            eprintln!("warm-up failed to start: {e:#}");
                            warming = None;
                        }
                    }
                }
            }
        }
        // A warm-up not done in time is given up, so it cannot keep the engine up for good.
        if warming.as_ref().is_some_and(|(_, asked)| asked.elapsed() >= WARM_LIMIT) {
            eprintln!("warm-up given up after {} s", WARM_LIMIT.as_secs());
            warming = None;
            warm_asked = None;
            if let Some(w) = warm_track.take() {
                retire(w);
            }
        }
        if let Some(w) = warm_track.as_mut() {
            for e in w.poll() {
                match e {
                    // The seed (no license by design) reaches PLAYING and then stops at
                    // decryption with 0x8004B896: either way the protected path is set up, and a
                    // Warm the app asked for meanwhile is answered under its own song.
                    TrackEvent::Playing { .. } => {
                        if !warm {
                            warm = true;
                            if let Some((id, asked)) = warming.take() {
                                let ms = asked.elapsed().as_millis() as u64;
                                if id == "seed" {
                                    eprintln!("seed warm-up done in {ms} ms");
                                    if let Some(app_id) = warm_asked.take() {
                                        out.emit(Event::Warmed { catalog_id: app_id, ms });
                                    }
                                } else {
                                    out.emit(Event::Warmed { catalog_id: id, ms });
                                }
                            }
                        }
                    }
                    TrackEvent::Error(m) if w.catalog_id == "seed" && is_no_license(&m) => {
                        if !warm {
                            warm = true;
                            let ms = warming.take().map_or(0, |(_, at)| at.elapsed().as_millis() as u64);
                            eprintln!("seed warm-up done in {ms} ms");
                            if let Some(app_id) = warm_asked.take() {
                                out.emit(Event::Warmed { catalog_id: app_id, ms });
                            }
                        }
                        warming = None;
                    }
                    TrackEvent::Error(m) => {
                        eprintln!("warm-up failed: {m}");
                        warming = None;
                        warm_asked = None;
                    }
                    _ => {}
                }
            }
            if warm || warming.is_none() {
                if let Some(w) = warm_track.take() {
                    retire(w);
                }
            }
        }

        // Start a pending play once its track is prepared and there is somewhere to play it.
        if let Some(p) = pending.as_ref() {
            // A new Play backdates the check, so the first try is immediate; then every 2 s.
            if prepared.contains_key(&p.catalog_id) && last_device_check.elapsed() >= DEVICE_RECHECK {
                last_device_check = Instant::now();
                if meter::output_available() {
                    let p = pending.take().expect("checked above");
                    let prep = prepared.remove(&p.catalog_id).expect("checked above");
                    match Track::start(Some(&client), &drm, prep, volume, p.position, true, Some(waker.clone())) {
                        Ok(t) => track = Some(t),
                        Err(e) => out.emit(Event::Error { catalog_id: Some(p.catalog_id), message: format!("{e:#}"), fatal: false }),
                    }
                    last_active = Instant::now();
                } else if !announced_no_output {
                    out.emit(Event::NoOutputDevice);
                    announced_no_output = true;
                }
            }
        }

        // Pipeline events.
        let mut end: Option<TrackEnd> = None;
        if let Some(t) = track.as_mut() {
            for e in t.poll() {
                match e {
                    TrackEvent::Playing { first } => {
                        warm = true;
                        out.emit(Event::Playing {
                        catalog_id: t.catalog_id.clone(),
                        position: t.position(),
                        duration: t.duration,
                        first_audio_ms: first.then(|| play_asked.elapsed().as_millis() as u64),
                        })
                    }
                    TrackEvent::Paused => {}
                    TrackEvent::Ended => {
                        out.emit(Event::Ended { catalog_id: t.catalog_id.clone() });
                        end.get_or_insert(TrackEnd::Ended);
                    }
                    TrackEvent::Waiting => eprintln!("{}: waiting for data", t.catalog_id),
                    TrackEvent::Error(m) => {
                        out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: m, fatal: false });
                        end = Some(TrackEnd::Failed);
                    }
                }
            }
        }
        if let Some(n) = next.as_mut() {
            for e in n.poll() {
                if let TrackEvent::Error(m) = e {
                    eprintln!("pre-built {} failed: {m}", n.catalog_id);
                    if let Some(n) = next.take() {
                        retire(n);
                    }
                    break;
                }
            }
        }
        if end.is_some() {
            if let Some(t) = track.take() {
                retire(t);
            }
            // Near-gapless: start the pre-built next track now, without waiting for the TUI (only
            // after a song played to its end: see hands_over).
            if hands_over(end, next.as_ref().map(|n| n.catalog_id.as_str()), wanted.first().map(String::as_str)) {
                track = next.take();
                if let Some(t) = track.as_mut() {
                    play_asked = Instant::now();
                    auto_advanced = Some((t.catalog_id.clone(), Instant::now()));
                    out.emit(Event::Loading { catalog_id: t.catalog_id.clone() });
                    if let Err(e) = t.resume() {
                        out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("{e:#}"), fatal: false });
                        track = None;
                    }
                }
            }
        }

        // Position, about four times a second while playing.
        if let Some(t) = track.as_ref().filter(|t| t.is_playing()) {
            last_active = Instant::now();
            if Instant::now() >= next_position {
                out.emit(Event::Position { catalog_id: t.catalog_id.clone(), position: t.position(), duration: t.duration });
                next_position = Instant::now() + position_every;
            }
        }

        // Keep the wanted set warm, a few at a time, and drop stale preparations.
        prepared.retain(|id, p| {
            p.prepared_at.elapsed() < PREPARED_TTL
                && (wanted.contains(id)
                    || pending.as_ref().is_some_and(|q| &q.catalog_id == id)
                    || p.prepared_at.elapsed() < KEEP_UNWANTED)
        });
        if prepared.len() > KEEP_PREPARED {
            let mut by_age: Vec<(String, Instant)> = prepared.iter().map(|(k, v)| (k.clone(), v.prepared_at)).collect();
            by_age.sort_by_key(|(_, at)| *at);
            for (id, _) in by_age.into_iter().take(prepared.len() - KEEP_PREPARED) {
                if !wanted.contains(&id) && pending.as_ref().is_none_or(|q| q.catalog_id != id) {
                    prepared.remove(&id);
                }
            }
        }
        // A Play still waiting for speakers (ten minutes on) whose preparation went stale is
        // prepared again once there are speakers, not before (see waits_for_speakers): the device
        // check keeps running meanwhile, so nothing goes to Apple while the speakers stay away.
        if let Some(q) = pending.as_ref() {
            let stale = !prepared.contains_key(&q.catalog_id) && !inflight.contains(&q.catalog_id);
            if stale && last_device_check.elapsed() >= DEVICE_RECHECK {
                last_device_check = Instant::now();
                if meter::output_available() {
                    inflight.insert(q.catalog_id.clone());
                    spawn_prepare(q.catalog_id.clone(), q.position);
                    // Once prepared, it starts at once (as after a new Play).
                    last_device_check = Instant::now() - DEVICE_RECHECK;
                }
            }
        }
        failed.retain(|_, at| at.elapsed() < FAILED_BACKOFF);
        let live: Vec<&str> = track.iter().chain(next.iter()).map(|t| t.catalog_id.as_str()).collect();
        // While a Play waits for speakers nothing else is prepared either: no song could play
        // before they return, and the wanted songs' preparations go stale every ten minutes, so
        // preparing them again would ask Apple for licenses all night.
        let speakers_away = announced_no_output && pending.is_some();
        let start: Vec<String> = if speakers_away {
            Vec::new()
        } else {
            to_prefetch(
                &wanted,
                |id| wanted_since.get(id).is_none_or(|t| t.elapsed() >= DWELL),
                |id| prepared.contains_key(id),
                &inflight,
                &live,
                &failed,
                Instant::now(),
                MAX_PREFETCH_WORKERS,
            )
                .into_iter()
                .cloned()
                .collect()
        };
        for id in start {
            inflight.insert(id.clone());
            spawn_prepare(id, 0.0);
        }

        // Pre-build the first wanted track paused: the next one while a track plays, or the song
        // under the cursor while idle, so Play on it is just "start".
        if next.is_none() && pending.is_none() {
            if let Some(id) = wanted.first().filter(|id| prepared.contains_key(*id)) {
                let not_current = track.as_ref().is_none_or(|t| &t.catalog_id != id);
                if not_current {
                    let prep = prepared.remove(id).expect("checked above");
                    match Track::start(Some(&client), &drm, prep, volume, 0.0, false, Some(waker.clone())) {
                        Ok(n) => next = Some(n),
                        Err(e) => eprintln!("pre-building {id} failed: {e:#}"),
                    }
                }
            }
        }

        // Nothing playing for a while: exit, so the PlayReady watchdog goes with us.
        let busy = playing || pending.is_some() || !inflight.is_empty() || warming.is_some();
        if !busy && last_active.elapsed() >= idle_limit {
            out.emit(Event::Exiting { reason: format!("idle for {} s", idle_limit.as_secs()) });
            return leave(out, move || drop((track, next, warm_track)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_failed_id_is_not_retried_until_the_backoff_passes() {
        let wanted = ids(&["bad", "good"]);
        let now = Instant::now();
        let mut failed = HashMap::new();
        failed.insert("bad".to_string(), now);
        let none = HashSet::new();
        let pick = |at: Instant| -> Vec<String> {
            to_prefetch(&wanted, |_| true, |_| false, &none, &[], &failed, at, 3).into_iter().cloned().collect()
        };
        assert_eq!(pick(now), ids(&["good"]));
        assert_eq!(pick(now + Duration::from_secs(59)), ids(&["good"]));
        assert_eq!(pick(now + FAILED_BACKOFF), ids(&["bad", "good"]));
    }

    #[test]
    fn a_song_is_prepared_only_after_it_stayed_wanted_for_the_dwell() {
        let wanted = ids(&["scrolled-past", "settled"]);
        let none = HashSet::new();
        let picked: Vec<String> = to_prefetch(&wanted, |id| id == "settled", |_| false, &none, &[], &HashMap::new(), Instant::now(), 3)
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(picked, ids(&["settled"]));
    }

    #[test]
    fn prepared_inflight_and_live_ids_are_skipped_and_the_worker_cap_holds() {
        let wanted = ids(&["a", "b", "c", "d", "e"]);
        let inflight: HashSet<String> = ["b".to_string()].into();
        let picked: Vec<String> = to_prefetch(
            &wanted,
            |_| true,
            |id| id == "a",
            &inflight,
            &["c"],
            &HashMap::new(),
            Instant::now(),
            3,
        )
        .into_iter()
        .cloned()
        .collect();
        // 3 workers, 1 busy: two slots, filled in order with the ids that still need work.
        assert_eq!(picked, ids(&["d", "e"]));
        let full: HashSet<String> = ["x", "y", "z"].iter().map(|s| s.to_string()).collect();
        assert!(to_prefetch(&wanted, |_| true, |_| false, &full, &[], &HashMap::new(), Instant::now(), 3).is_empty());
    }

    /// The loop's timers for a state with nothing but what the arguments say.
    fn quiet(now: Instant) -> Timers {
        Timers::at(now, false, now, None, now, std::iter::empty(), None, false, now + Duration::from_secs(600))
    }

    #[test]
    fn a_play_waiting_for_its_song_sets_no_timer_so_the_loop_cannot_spin() {
        let now = Instant::now();
        let long_ago = now - Duration::from_secs(30);
        // A Play backdates the device check so the first try is immediate; its song is still
        // being prepared, and the engine is busy: nothing to wait for but the preparation.
        let t = Timers::at(now, false, now, Some(false), long_ago, std::iter::empty(), None, true, long_ago);
        assert_eq!(t.earliest(), None, "{t:?}");
        // Prepared, waiting for speakers: the device check every 2 s.
        let t = Timers::at(now, false, now, Some(true), now, std::iter::empty(), None, true, long_ago);
        assert_eq!(t.earliest(), Some(now + DEVICE_RECHECK));
    }

    #[test]
    fn the_idle_exit_waits_only_while_nothing_keeps_the_engine_busy() {
        let now = Instant::now();
        let overdue = now - Duration::from_secs(1);
        // A prefetch or warm-up running long past the idle limit used to leave an idle deadline
        // in the past: a 100% CPU spin.
        let busy = Timers::at(now, false, now, None, now, std::iter::empty(), None, true, overdue);
        assert_eq!(busy.earliest(), None);
        let idle = Timers::at(now, false, now, None, now, std::iter::empty(), None, false, overdue);
        assert_eq!(idle.earliest(), Some(overdue), "due at once: the loop exits on this pass");
        assert_eq!(quiet(now).earliest(), Some(now + Duration::from_secs(600)));
    }

    #[test]
    fn playing_dwells_and_warm_ups_each_bring_their_own_timer() {
        let now = Instant::now();
        let ms = |n: u64| now + Duration::from_millis(n);
        let playing = Timers::at(now, true, ms(250), None, now, std::iter::empty(), None, true, now);
        assert_eq!(playing.earliest(), Some(ms(250)));
        // Only dwells still running count (one already over waits for a free worker instead).
        let dwells = Timers::at(now, false, now, None, now, [ms(390), ms(120), now - Duration::from_millis(5)].into_iter(), None, false, ms(600_000));
        assert_eq!(dwells.earliest(), Some(ms(120)));
        let since = now - Duration::from_secs(10);
        let warming = Timers::at(now, false, now, None, now, std::iter::empty(), Some(since), true, now);
        assert_eq!(warming.earliest(), Some(since + WARM_LIMIT), "a warm-up is never waited on for ever");
    }

    #[test]
    fn only_a_song_that_played_to_its_end_hands_over_to_the_next() {
        // Played to its end, the next is still first in line: it starts by itself.
        assert!(hands_over(Some(TrackEnd::Ended), Some("b"), Some("b")));
        // A failed song stops there: the app shows it stopped and decides what plays.
        assert!(!hands_over(Some(TrackEnd::Failed), Some("b"), Some("b")));
        // Nothing ended, nothing pre-built, or the next is no longer first.
        assert!(!hands_over(None, Some("b"), Some("b")));
        assert!(!hands_over(Some(TrackEnd::Ended), None, Some("b")));
        assert!(!hands_over(Some(TrackEnd::Ended), None, None));
        assert!(!hands_over(Some(TrackEnd::Ended), Some("b"), Some("c")));
    }

    #[test]
    fn a_play_whose_preparation_went_stale_waits_for_speakers_not_for_apple() {
        let now = Instant::now();
        // Being prepared: woken by the preparation, no timer.
        assert!(!waits_for_speakers(false, true));
        // Prepared, or its preparation gone stale (none running): the device check runs every
        // 2 s, and nothing else (preparing again waits for speakers).
        assert!(waits_for_speakers(true, false));
        assert!(waits_for_speakers(false, false));
        let t = Timers::at(now, false, now, Some(waits_for_speakers(false, false)), now, std::iter::empty(), None, true, now);
        assert_eq!(t.earliest(), Some(now + DEVICE_RECHECK));
    }

    #[test]
    fn a_panicking_preparation_still_answers() {
        let r: Result<u8> = without_panics("preparing 5", || panic!("a bug"));
        let e = r.unwrap_err().to_string();
        assert!(e.contains("preparing 5") && e.contains("unexpectedly"), "{e}");
        assert_eq!(without_panics("preparing 6", || Ok(6)).unwrap(), 6);
    }

    #[test]
    fn budget_a_loop_pass_with_the_largest_wanted_set_is_cheap() {
        // Largest plausible input: 500 wanted songs (the longest queue an AI client lists), a
        // dwell running for each, half of them failed recently, computed as 10,000 loop passes.
        let now = Instant::now();
        let wanted: Vec<String> = (0..500).map(|i| format!("{}", 1_000_000_000u64 + i)).collect();
        let since: HashMap<String, Instant> = wanted.iter().map(|id| (id.clone(), now)).collect();
        let failed: HashMap<String, Instant> = wanted.iter().step_by(2).map(|id| (id.clone(), now)).collect();
        let inflight = HashSet::new();
        let t = Instant::now();
        let mut picked = 0;
        for _ in 0..10_000 {
            let timers = Timers::at(
                now,
                false,
                now,
                None,
                now,
                since.values().map(|s| *s + DWELL),
                None,
                false,
                now + Duration::from_secs(600),
            );
            assert_eq!(timers.earliest(), Some(now + DWELL));
            picked += to_prefetch(&wanted, |_| true, |_| false, &inflight, &[], &failed, now, MAX_PREFETCH_WORKERS).len();
        }
        let took = t.elapsed();
        assert_eq!(picked, 10_000 * MAX_PREFETCH_WORKERS);
        assert!(took < Duration::from_secs(1), "10,000 loop passes took {took:?}");
    }
}
