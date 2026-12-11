//! `am-engine serve`: the long-running engine the TUI drives over stdin/stdout (am_protocol).
//!
//! One thread owns the playing track and answers commands; network work (stream lookup,
//! license, first bytes) runs on worker threads, so a Play for a prefetched track starts with no
//! network round trip at all. The process exits after `AM_ENGINE_IDLE_SECS` (default 60) with
//! nothing playing, because Windows' PlayReady stack keeps a display-polling watchdog thread
//! alive for as long as the process lives.

use crate::apple::Client;
use crate::drm::Drm;
use crate::meter;
use crate::player::{prepare, Prepared, Track, TrackEvent};
use am_protocol::{decode, encode, Command, Event};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Prepared tracks older than this are dropped (Apple asks for license renewal after ~13 min).
const PREPARED_TTL: Duration = Duration::from_secs(600);
const MAX_PREFETCH_WORKERS: usize = 3;

fn emit(ev: &Event) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", encode(ev));
    let _ = out.flush();
}

struct Pending {
    catalog_id: String,
    position: f64,
}

pub fn serve() -> Result<()> {
    let t0 = Instant::now();
    am_media::win::ensure_com();
    let client = Client::new()?;
    let drm = Arc::new(Drm::open()?);
    emit(&Event::Ready { startup_ms: t0.elapsed().as_millis() as u64 });
    let idle_limit = Duration::from_secs(
        std::env::var("AM_ENGINE_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60),
    );

    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            // Some writers (PowerShell's redirected stdin) open with a UTF-8 byte-order mark.
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() {
                continue;
            }
            match decode::<Command>(line) {
                Ok(c) => {
                    if cmd_tx.send(c).is_err() {
                        return;
                    }
                }
                Err(e) => eprintln!("bad command line ({e}): {line}"),
            }
        }
        // The TUI went away: shut down.
        let _ = cmd_tx.send(Command::Shutdown);
    });

    let (prep_tx, prep_rx) = mpsc::channel::<(String, f64, Result<Prepared>)>();
    let spawn_prepare = |id: String, position: f64| {
        let (client, drm, tx) = (client.clone(), drm.clone(), prep_tx.clone());
        std::thread::spawn(move || {
            am_media::win::ensure_com();
            let r = prepare(&client, &drm, &id, position);
            let _ = tx.send((id, position, r));
        });
    };

    let mut track: Option<Track> = None;
    let mut prepared: HashMap<String, Prepared> = HashMap::new();
    let mut inflight: HashSet<String> = HashSet::new();
    let mut wanted: Vec<String> = Vec::new();
    let mut pending: Option<Pending> = None;
    let mut volume = 1.0f64;
    let mut last_active = Instant::now();
    let mut last_position = Instant::now();
    let mut last_device_check = Instant::now();
    let mut announced_no_output = false;
    let mut play_asked = Instant::now();

    loop {
        let playing = track.as_ref().is_some_and(|t| t.is_playing());
        let wait = if playing || pending.is_some() || !inflight.is_empty() { 50 } else { 500 };
        let cmd = match cmd_rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(c) => Some(c),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(Command::Shutdown),
        };

        if let Some(cmd) = cmd {
            last_active = Instant::now();
            match cmd {
                Command::Play { catalog_id, position } => {
                    track = None; // stop what was playing
                    emit(&Event::Loading { catalog_id: catalog_id.clone() });
                    let position = position.unwrap_or(0.0).max(0.0);
                    if !prepared.contains_key(&catalog_id) && !inflight.contains(&catalog_id) {
                        inflight.insert(catalog_id.clone());
                        spawn_prepare(catalog_id.clone(), position);
                    }
                    play_asked = Instant::now();
                    pending = Some(Pending { catalog_id, position });
                    announced_no_output = false;
                }
                Command::Pause => {
                    if let Some(t) = track.as_mut() {
                        match t.pause() {
                            Ok(()) => emit(&Event::Paused { catalog_id: t.catalog_id.clone(), position: t.position() }),
                            Err(e) => emit(&Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("pause: {e:#}") }),
                        }
                    }
                }
                Command::Resume => {
                    if let Some(t) = track.as_mut() {
                        if let Err(e) = t.resume() {
                            emit(&Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("resume: {e:#}") });
                        }
                    }
                }
                Command::Seek { position } => {
                    if let Some(t) = track.as_ref() {
                        if let Err(e) = t.seek(position) {
                            emit(&Event::Error { catalog_id: Some(t.catalog_id.clone()), message: format!("seek: {e:#}") });
                        }
                    }
                }
                Command::SetVolume { volume: v } => {
                    volume = v.clamp(0.0, 1.0);
                    if let Some(t) = track.as_ref() {
                        let _ = t.set_volume(volume);
                    }
                }
                Command::Stop => {
                    track = None;
                    pending = None;
                }
                Command::Prefetch { catalog_ids } => {
                    wanted = catalog_ids;
                    prepared.retain(|id, _| wanted.contains(id) || pending.as_ref().is_some_and(|p| &p.catalog_id == id));
                }
                Command::Shutdown => {
                    emit(&Event::Exiting { reason: "shutdown".into() });
                    return Ok(());
                }
            }
        }

        // Prepared tracks coming back from workers.
        while let Ok((id, _pos, r)) = prep_rx.try_recv() {
            inflight.remove(&id);
            match r {
                Ok(p) => {
                    eprintln!("prepared {id}: lookup {} ms, license {} ms, bytes {} ms", p.lookup_ms, p.license_ms, p.bytes_ms);
                    if !pending.as_ref().is_some_and(|q| q.catalog_id == id) {
                        emit(&Event::Prefetched { catalog_id: id.clone() });
                    }
                    prepared.insert(id, p);
                }
                Err(e) => {
                    let is_pending = pending.as_ref().is_some_and(|q| q.catalog_id == id);
                    if is_pending {
                        pending = None;
                        emit(&Event::Error { catalog_id: Some(id), message: format!("{e:#}") });
                    } else {
                        eprintln!("prefetch {id} failed: {e:#}");
                    }
                }
            }
        }

        // Start a pending play once its track is prepared and there is somewhere to play it.
        if let Some(p) = pending.as_ref() {
            if prepared.contains_key(&p.catalog_id) {
                if meter::output_available() {
                    let p = pending.take().expect("checked above");
                    let prep = prepared.remove(&p.catalog_id).expect("checked above");
                    // A track prefetched from the start and played from later seeks on start.
                    match Track::start(&client, &drm, prep, volume, p.position) {
                        Ok(t) => track = Some(t),
                        Err(e) => emit(&Event::Error { catalog_id: Some(p.catalog_id), message: format!("{e:#}") }),
                    }
                    last_active = Instant::now();
                } else if !announced_no_output || last_device_check.elapsed() > Duration::from_secs(2) {
                    if !announced_no_output {
                        emit(&Event::NoOutputDevice);
                        announced_no_output = true;
                    }
                    last_device_check = Instant::now();
                }
            }
        }

        // Track events and position.
        let mut ended = false;
        if let Some(t) = track.as_mut() {
            for e in t.poll() {
                match e {
                    TrackEvent::Playing { first } => emit(&Event::Playing {
                        catalog_id: t.catalog_id.clone(),
                        position: t.position(),
                        duration: t.duration,
                        first_audio_ms: first.then(|| play_asked.elapsed().as_millis() as u64),
                    }),
                    TrackEvent::Paused => {}
                    TrackEvent::Ended => {
                        emit(&Event::Ended { catalog_id: t.catalog_id.clone() });
                        ended = true;
                    }
                    TrackEvent::Waiting => eprintln!("{}: waiting for data", t.catalog_id),
                    TrackEvent::Error(m) => {
                        emit(&Event::Error { catalog_id: Some(t.catalog_id.clone()), message: m });
                        ended = true;
                    }
                }
            }
            if t.is_playing() {
                last_active = Instant::now();
                if last_position.elapsed() >= Duration::from_millis(250) {
                    emit(&Event::Position { catalog_id: t.catalog_id.clone(), position: t.position(), duration: t.duration });
                    last_position = Instant::now();
                }
            }
        }
        if ended {
            track = None;
        }

        // Keep the wanted set warm, a few at a time, and drop stale preparations.
        prepared.retain(|_, p| p.prepared_at.elapsed() < PREPARED_TTL);
        for id in &wanted {
            if inflight.len() >= MAX_PREFETCH_WORKERS {
                break;
            }
            if !prepared.contains_key(id) && !inflight.contains(id) && track.as_ref().is_none_or(|t| &t.catalog_id != id) {
                inflight.insert(id.clone());
                spawn_prepare(id.clone(), 0.0);
            }
        }

        // Nothing playing for a while: exit, so the PlayReady watchdog goes with us.
        let busy = track.as_ref().is_some_and(|t| t.is_playing()) || pending.is_some() || !inflight.is_empty();
        if !busy && last_active.elapsed() >= idle_limit {
            emit(&Event::Exiting { reason: format!("idle for {} s", idle_limit.as_secs()) });
            return Ok(());
        }
    }
}
