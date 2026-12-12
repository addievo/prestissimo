//! `am-engine serve`: the long-running engine the TUI drives over stdin/stdout (am_protocol).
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
//! The process exits after `AM_ENGINE_IDLE_SECS` (default 600) with nothing playing: Windows'
//! PlayReady stack keeps a display-polling watchdog thread alive for as long as it lives, and
//! staying alive is what keeps the engine warm. The TUI warms a new engine on the next key.

use crate::apple::Client;
use crate::drm::Drm;
use crate::meter;
use crate::outbox::Outbox;
use crate::player::{is_no_license, load_seed, prepare, retire, save_seed, Prepared, Track, TrackEvent, Waker};
use am_protocol::{decode, Command, Event};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Prepared tracks older than this are dropped (Apple asks for license renewal after ~13 min).
const PREPARED_TTL: Duration = Duration::from_secs(600);
const MAX_PREFETCH_WORKERS: usize = 3;
/// Position report cadence while playing; `AM_POSITION_MS` overrides it (benchmarks use 10).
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
    let out = Outbox::new(std::io::stdout());
    am_media::win::ensure_com();
    // Apple (network) and Windows' DRM module (local, ~2 s) start side by side.
    let client = std::thread::spawn(Client::new);
    let drm = Arc::new(Drm::open()?);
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
    let client = client.join().map_err(|_| anyhow::anyhow!("the Apple client thread panicked"))??;
    out.emit(Event::Ready { startup_ms: t0.elapsed().as_millis() as u64 });
    let position_every = Duration::from_millis(
        std::env::var("AM_POSITION_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(POSITION_EVERY_DEFAULT_MS).max(5),
    );
    let idle_limit = Duration::from_secs(
        std::env::var("AM_ENGINE_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(600),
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
            am_media::win::ensure_com();
            let r = prepare(&client, &drm, &id, position);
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
        // Sleep until a message, the next position report, a device re-check or the idle exit.
        let playing = track.as_ref().is_some_and(|t| t.is_playing());
        let now = Instant::now();
        let mut deadline = if playing {
            next_position
        } else if pending.is_some() {
            last_device_check + DEVICE_RECHECK
        } else {
            last_active + idle_limit
        };
        // Wake when a wanted song's dwell is over (if it still needs preparing).
        for (id, since) in &wanted_since {
            let due = *since + DWELL;
            if due > now && !prepared.contains_key(id) && !inflight.contains(id) {
                deadline = deadline.min(due);
            }
        }
        let msg = match rx.recv_timeout(deadline.saturating_duration_since(now)) {
            Ok(m) => Some(m),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(Msg::Cmd(Command::Shutdown)),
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
                            // The TUI's auto-advance for the track we already started: keep it.
                            auto_advanced = None;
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
                                out.emit(Event::Error { catalog_id: Some(catalog_id), message: format!("{e:#}") });
                                track = None;
                            }
                            pending = None;
                        } else {
                            if let Some(t) = track.take() {
                                retire(t); // stop what was playing, without waiting for its teardown
                            }
                            out.emit(Event::Loading { catalog_id: catalog_id.clone() });
                            play_asked = Instant::now();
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
                                Err(e) => out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("pause: {e:#}") }),
                            }
                        }
                    }
                    Command::Resume => {
                        if let Some(t) = track.as_mut() {
                            if let Err(e) = t.resume() {
                                out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("resume: {e:#}") });
                            }
                        }
                    }
                    Command::Seek { position } => {
                        if let Some(t) = track.as_ref() {
                            if let Err(e) = t.seek(position) {
                                out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("seek: {e:#}") });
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
                        wanted = catalog_ids;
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
                        out.emit(Event::Exiting { reason: "shutdown".into() });
                        drop((track, next, warm_track));
                        out.close(Duration::from_millis(500));
                        return Ok(());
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
                        if pending.as_ref().is_some_and(|q| q.catalog_id == id) {
                            pending = None;
                            out.emit(Event::Error { catalog_id: Some(id), message: format!("{e:#}") });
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
                        Err(e) => out.emit(Event::Error { catalog_id: Some(p.catalog_id), message: format!("{e:#}") }),
                    }
                    last_active = Instant::now();
                } else if !announced_no_output {
                    out.emit(Event::NoOutputDevice);
                    announced_no_output = true;
                }
            }
        }

        // Pipeline events.
        let mut ended = false;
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
                        ended = true;
                    }
                    TrackEvent::Waiting => eprintln!("{}: waiting for data", t.catalog_id),
                    TrackEvent::Error(m) => {
                        out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: m });
                        ended = true;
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
        if ended {
            if let Some(t) = track.take() {
                retire(t);
            }
            // Near-gapless: start the pre-built next track now, without waiting for the TUI.
            if next.as_ref().is_some_and(|n| wanted.first() == Some(&n.catalog_id)) {
                track = next.take();
                if let Some(t) = track.as_mut() {
                    play_asked = Instant::now();
                    auto_advanced = Some((t.catalog_id.clone(), Instant::now()));
                    out.emit(Event::Loading { catalog_id: t.catalog_id.clone() });
                    if let Err(e) = t.resume() {
                        out.emit(Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("{e:#}") });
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
                if !wanted.contains(&id) {
                    prepared.remove(&id);
                }
            }
        }
        failed.retain(|_, at| at.elapsed() < FAILED_BACKOFF);
        let live: Vec<&str> = track.iter().chain(next.iter()).map(|t| t.catalog_id.as_str()).collect();
        let start: Vec<String> =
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
                .collect();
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
            drop((track, next, warm_track));
            out.close(Duration::from_millis(500));
            return Ok(());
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
}
