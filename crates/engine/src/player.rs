//! Tracks through the protected Media Foundation pipeline, in two steps:
//!
//! - [`prepare`]: stream lookup, license and the first audio bytes (all network), safe to run on
//!   a worker thread ahead of time. This is what prefetching keeps warm.
//! - [`Track::start`]: the protected source fed with still-encrypted AAC samples and a protected
//!   Media Engine on it; the rest of the file streams in behind playback.

use crate::apple::Client;
use crate::drm::{Drm, License};
use crate::hls::{self, MediaPlaylist};
use am_media::fmp4::{Output, SampleReader};
use am_media::win::{playready, protected_source};
use anyhow::{anyhow, Context, Result};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::BSTR;
use windows::Win32::Media::MediaFoundation::*;

/// Segments per range request once playback has started (~1.2 MB, ~30 s of audio).
const SEGMENTS_PER_FETCH: usize = 3;

/// Everything a track needs before its pipeline starts.
pub struct Prepared {
    pub catalog_id: String,
    pub playlist: MediaPlaylist,
    pub license: License,
    pub init: Vec<u8>,
    /// The segment playback starts in, and its bytes.
    pub start_segment: usize,
    pub first: Vec<u8>,
    pub prepared_at: Instant,
    /// Lookup, license, first bytes: milliseconds from the start of `prepare`.
    pub lookup_ms: u64,
    pub license_ms: u64,
    pub bytes_ms: u64,
}

// SAFETY: the only non-Send field is the license's PlayReady session, a free-threaded Media
// Foundation object; every engine thread joins the multithreaded apartment (`ensure_com`).
unsafe impl Send for Prepared {}

/// Stream lookup, license and the first audio bytes for one track, starting at `position` s.
pub fn prepare(client: &Client, drm: &Drm, catalog_id: &str, position: f64) -> Result<Prepared> {
    let t0 = Instant::now();
    let assets = client.web_playback(catalog_id)?;
    let asset = ["ctrp256", "ctrp64"]
        .iter()
        .find_map(|f| assets.iter().find(|a| a.flavor.ends_with(f)))
        .ok_or_else(|| {
            anyhow!("no AES-CTR stream for {catalog_id} (flavors: {:?})", assets.iter().map(|a| &a.flavor).collect::<Vec<_>>())
        })?;
    let playlist = hls::parse(&client.get_text(&asset.url)?, &asset.url)?;
    let lookup_ms = t0.elapsed().as_millis() as u64;

    // First bytes on another thread while the license is acquired here.
    let start_segment = playlist.segment_at(position);
    let fetcher = client.clone();
    let (file, init, seg) = (playlist.file.clone(), playlist.init.clone(), playlist.segments[start_segment].clone());
    let bytes = std::thread::spawn(move || -> Result<(Vec<u8>, Vec<u8>, u64)> {
        let (init_bytes, first) = if init.offset + init.len == seg.offset {
            // Init and start segment are adjacent: one request.
            let mut all = fetcher.get_range(&file, init.offset, seg.offset + seg.len - 1)?;
            let first = all.split_off(init.len as usize);
            (all, first)
        } else {
            let f2 = fetcher.clone();
            let file2 = file.clone();
            let init_req = std::thread::spawn(move || f2.get_range(&file2, init.offset, init.offset + init.len - 1));
            let first = fetcher.get_range(&file, seg.offset, seg.offset + seg.len - 1)?;
            (init_req.join().map_err(|_| anyhow!("init fetch panicked"))??, first)
        };
        Ok((init_bytes, first, t0.elapsed().as_millis() as u64))
    });
    let license = drm.license(client, catalog_id, &playlist.key_id, &playlist.key_uri)?;
    let license_ms = t0.elapsed().as_millis() as u64;
    let (init, first, bytes_ms) = bytes.join().map_err(|_| anyhow!("first-bytes thread panicked"))??;
    Ok(Prepared {
        catalog_id: catalog_id.to_string(),
        playlist,
        license,
        init,
        start_segment,
        first,
        prepared_at: Instant::now(),
        lookup_ms,
        license_ms,
        bytes_ms,
    })
}

/// What a running track reports.
#[derive(Debug, PartialEq)]
pub enum TrackEvent {
    /// Audio started; `first` on the first time only.
    Playing { first: bool },
    Paused,
    Ended,
    Waiting,
    Error(String),
}

/// A track playing (or paused) through the protected pipeline.
pub struct Track {
    pub catalog_id: String,
    pub duration: f64,
    engine: IMFMediaEngineEx,
    events: mpsc::Receiver<(u32, usize, u32)>,
    _license: License,
    _feed: protected_source::Feed,
    _streamer: JoinHandle<Result<()>>,
    started_audio: bool,
    playing: bool,
}

impl Track {
    /// Builds the pipeline from a prepared track and starts playback at `position` seconds.
    pub fn start(client: &Client, drm: &Drm, p: Prepared, volume: f64, position: f64) -> Result<Track> {
        let mut reader = SampleReader::new();
        let mut outs = reader.push(&p.init);
        outs.extend(reader.push(&p.first));
        let track = reader
            .tracks()
            .iter()
            .find(|t| !t.video)
            .cloned()
            .ok_or_else(|| anyhow!("no audio track in the init segment"))?;
        let media_type = protected_source::media_type(&track)
            .ok_or_else(|| anyhow!("unsupported codec {:?}", track.codec))??;
        let trust = Arc::new(protected_source::Trust::new(drm.cdm.clone()));
        let spec = protected_source::StreamSpec { media_type, protected: track.encryption.is_some() };
        let (source, feed) = protected_source::create(vec![spec], trust).context("protected source")?;
        for o in outs {
            if let Output::Sample(id, s) = o {
                if id == track.id {
                    feed.push(0, s);
                }
            }
        }

        let (etx, events) = mpsc::channel();
        let extension = protected_source::extension(source);
        let engine = playready::protected_engine(&drm.cdm, etx, Some(&extension), None).context("protected media engine")?;
        // SAFETY: plain calls on the engine we just created.
        unsafe {
            engine.SetVolume(volume.clamp(0.0, 1.0))?;
            engine.SetSource(&BSTR::from(protected_source::URL))?;
            if position > 0.0 {
                engine.SetCurrentTime(position)?;
            }
            engine.Play()?;
        }

        // The rest of the file, from the segment after the first one we have.
        let streamer = {
            let (client, feed, pl) = (client.clone(), feed.clone(), p.playlist.clone());
            let (track_id, mut i) = (track.id, p.start_segment + 1);
            std::thread::spawn(move || -> Result<()> {
                while i < pl.segments.len() {
                    let last = (i + SEGMENTS_PER_FETCH).min(pl.segments.len()) - 1;
                    let bytes = client.get_range(&pl.file, pl.segments[i].offset, pl.end_of(last) - 1)?;
                    for o in reader.push(&bytes) {
                        if let Output::Sample(id, s) = o {
                            if id == track_id {
                                feed.push(0, s);
                            }
                        }
                    }
                    i = last + 1;
                }
                feed.end(0);
                Ok(())
            })
        };

        Ok(Track {
            catalog_id: p.catalog_id,
            duration: p.playlist.duration(),
            engine,
            events,
            _license: p.license,
            _feed: feed,
            _streamer: streamer,
            started_audio: false,
            playing: true,
        })
    }

    /// Engine events since the last call, without blocking.
    pub fn poll(&mut self) -> Vec<TrackEvent> {
        let mut out = Vec::new();
        while let Ok((e, _, _)) = self.events.try_recv() {
            let e = MF_MEDIA_ENGINE_EVENT(e as i32);
            if e == MF_MEDIA_ENGINE_EVENT_PLAYING {
                self.playing = true;
                out.push(TrackEvent::Playing { first: !std::mem::replace(&mut self.started_audio, true) });
            } else if e == MF_MEDIA_ENGINE_EVENT_PAUSE {
                self.playing = false;
                out.push(TrackEvent::Paused);
            } else if e == MF_MEDIA_ENGINE_EVENT_ENDED {
                self.playing = false;
                out.push(TrackEvent::Ended);
            } else if e == MF_MEDIA_ENGINE_EVENT_WAITING {
                out.push(TrackEvent::Waiting);
            } else if e == MF_MEDIA_ENGINE_EVENT_ERROR {
                self.playing = false;
                // SAFETY: reading the engine's error object.
                let detail = unsafe { self.engine.GetError() }
                    .ok()
                    .map(|m| unsafe { format!("code {} ({:?})", m.GetErrorCode(), m.GetExtendedErrorCode()) })
                    .unwrap_or_else(|| "unknown".into());
                out.push(TrackEvent::Error(format!("media engine error {detail}")));
            }
        }
        out
    }

    pub fn position(&self) -> f64 {
        // SAFETY: reading the playback clock.
        unsafe { self.engine.GetCurrentTime() }
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn pause(&mut self) -> Result<()> {
        // SAFETY: plain call on our engine.
        unsafe { self.engine.Pause() }?;
        self.playing = false;
        Ok(())
    }

    pub fn resume(&mut self) -> Result<()> {
        // SAFETY: plain call on our engine.
        unsafe { self.engine.Play() }?;
        self.playing = true;
        Ok(())
    }

    pub fn set_volume(&self, volume: f64) -> Result<()> {
        // SAFETY: plain call on our engine.
        Ok(unsafe { self.engine.SetVolume(volume.clamp(0.0, 1.0)) }?)
    }

    /// Seeks within what is buffered; the caller restarts the track for a jump past it.
    pub fn seek(&self, position: f64) -> Result<()> {
        // SAFETY: plain call on our engine.
        Ok(unsafe { self.engine.SetCurrentTime(position.max(0.0)) }?)
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        // SAFETY: tearing down our own engine; the license drops after it.
        unsafe {
            let _ = self.engine.Pause();
            let _ = self.engine.Shutdown();
        }
    }
}

/// The `play` command: prepare, start, and run until the end or `limit`.
pub fn play_once(client: &Client, drm: &Drm, catalog_id: &str, volume: f64, limit: Option<Duration>) -> Result<()> {
    let t0 = Instant::now();
    let p = prepare(client, drm, catalog_id, 0.0)?;
    eprintln!("  prepared: lookup {} ms, license {} ms, first bytes {} ms", p.lookup_ms, p.license_ms, p.bytes_ms);
    let mut track = Track::start(client, drm, p, volume, 0.0)?;
    eprintln!("  pipeline built at {} ms", t0.elapsed().as_millis());
    let meter = crate::meter::Meter::open().ok();
    let (mut peak, mut last_report, started) = (0f32, Instant::now(), Instant::now());
    loop {
        for e in track.poll() {
            match e {
                TrackEvent::Playing { first: true } => eprintln!("  first audio at {} ms", t0.elapsed().as_millis()),
                TrackEvent::Ended => return Ok(()),
                TrackEvent::Error(m) => anyhow::bail!(m),
                TrackEvent::Waiting => eprintln!("  waiting for data"),
                _ => {}
            }
        }
        if let Some(m) = &meter {
            peak = peak.max(m.peak());
        }
        if last_report.elapsed() >= Duration::from_secs(5) {
            eprintln!("  {:6.1} / {:6.1} s   speaker peak (last 5 s) {peak:.3}", track.position(), track.duration);
            peak = 0.0;
            last_report = Instant::now();
        }
        if limit.is_some_and(|l| started.elapsed() >= l) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
