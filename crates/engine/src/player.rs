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
/// A seek further than this re-fills the source from the target segment instead of letting the
/// protected decoder chew through (and discard) every sample in between (measured: 1.2 s for a
/// 4-minute jump that way).
const SEEK_REFILL_OVER: f64 = 20.0;

/// A track's downloaded segment bytes (kept so a far seek can re-parse from its target) and the
/// next segment whose samples go into the source. The streamer and seeks share it under one
/// lock, so their pushes never interleave out of order.
struct Store {
    init: Vec<u8>,
    segs: Vec<Option<Arc<Vec<u8>>>>,
    next_push: usize,
}

/// `AM_TRACE=1`: millisecond-stamped diagnostics on stderr (events, fetches, source queue).
pub fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("AM_TRACE").is_some())
}
pub fn trace_ms() -> u128 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis()
}
macro_rules! trace {
    ($($a:tt)*) => {
        if tracing() {
            eprintln!("[{:>6} ms] {}", trace_ms(), format!($($a)*));
        }
    };
}

fn event_name(e: i32) -> &'static str {
    match e {
        1 => "LOADSTART", 2 => "PROGRESS", 3 => "SUSPEND", 4 => "ABORT", 5 => "ERROR", 6 => "EMPTIED",
        7 => "STALLED", 8 => "PLAY", 9 => "PAUSE", 10 => "LOADEDMETADATA", 11 => "LOADEDDATA",
        12 => "WAITING", 13 => "PLAYING", 14 => "CANPLAY", 15 => "CANPLAYTHROUGH", 16 => "SEEKING",
        17 => "SEEKED", 18 => "TIMEUPDATE", 19 => "ENDED", 20 => "RATECHANGE", 21 => "DURATIONCHANGE",
        22 => "VOLUMECHANGE", 1000 => "FORMATCHANGE", 1001 => "PURGEQUEUEDEVENTS", 1002 => "TIMELINE_MARKER",
        1003 => "BALANCECHANGE", 1004 => "DOWNLOADCOMPLETE", 1005 => "BUFFERINGSTARTED", 1006 => "BUFFERINGENDED",
        1007 => "FRAMESTEPCOMPLETED", 1008 => "NOTIFYSTABLESTATE", 1009 => "FIRSTFRAMEREADY", 1010 => "TRACKSCHANGE",
        1011 => "OPMINFO", 1012 => "RESOURCELOST", 1013 => "DELAYLOADEVENT_CHANGED", 1014 => "STREAMRENDERINGERROR",
        1015 => "SUPPORTEDRATES_CHANGED", 1016 => "AUDIOENDPOINTCHANGE",
        _ => "?",
    }
}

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

/// Whether a track error is Windows reporting that the protected pipeline reached decryption
/// without a license (0x8004B896). For the seed warm-up, which has no license by design, that is
/// the expected end: Windows' protected path is set up by then, which is all the warm-up is for.
pub fn is_no_license(message: &str) -> bool {
    message.contains("0x8004B896")
}

/// Called (from a Media Foundation thread) whenever a track has engine events to poll.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// A track playing (or paused) through the protected pipeline.
pub struct Track {
    pub catalog_id: String,
    pub duration: f64,
    engine: IMFMediaEngineEx,
    events: mpsc::Receiver<(u32, usize, u32)>,
    _license: License,
    pub(crate) _feed: protected_source::Feed,
    _streamer: JoinHandle<Result<()>>,
    store: Arc<std::sync::Mutex<Store>>,
    playlist: MediaPlaylist,
    track_id: u32,
    started_audio: bool,
    playing: bool,
}

impl Track {
    /// Builds the pipeline from a prepared track at `position` seconds. With `autoplay` it starts
    /// playing; without, it preloads paused (the next track, ready to start on [`Track::resume`]).
    /// `wake` is called whenever engine events arrive, for an event-driven caller.
    pub fn start(
        client: Option<&Client>,
        drm: &Drm,
        p: Prepared,
        volume: f64,
        position: f64,
        autoplay: bool,
        wake: Option<Waker>,
    ) -> Result<Track> {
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
        let mut first_n = 0;
        for o in outs {
            if let Output::Sample(id, s) = o {
                if id == track.id {
                    feed.push(0, s);
                    first_n += 1;
                }
            }
        }
        trace!(
            "source created: {first_n} samples from the first segment ({} KB init, {} KB segment); codec {:?}, {} Hz, {} ch",
            p.init.len() / 1024, p.first.len() / 1024, track.codec, track.sample_rate, track.channels
        );

        // Engine events go through a forwarder that also wakes the caller.
        let (etx, engine_events) = mpsc::channel::<(u32, usize, u32)>();
        let (ftx, events) = mpsc::channel();
        std::thread::Builder::new().name("engine-events".into()).spawn(move || {
            for e in engine_events {
                if ftx.send(e).is_err() {
                    return;
                }
                if let Some(w) = &wake {
                    w();
                }
            }
        })?;
        let extension = protected_source::extension(source);
        let engine = playready::protected_engine(&drm.cdm, etx, Some(&extension), None).context("protected media engine")?;
        // SAFETY: plain calls on the engine we just created.
        unsafe {
            engine.SetVolume(volume.clamp(0.0, 1.0))?;
            engine.SetSource(&BSTR::from(protected_source::URL))?;
            if position > 0.0 {
                engine.SetCurrentTime(position)?;
            }
            if autoplay {
                engine.Play()?;
            } else {
                engine.SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC)?;
            }
        }
        trace!("{} engine created ({}); queue: {}", p.catalog_id, if autoplay { "playing" } else { "preloading paused" }, feed.describe());

        // The rest of the file, from the segment after the first one we have. Bytes are kept per
        // segment for far seeks; samples go into the source while the feed is at this segment.
        let mut segs = vec![None; p.playlist.segments.len()];
        segs[p.start_segment] = Some(Arc::new(p.first.clone()));
        let store = Arc::new(std::sync::Mutex::new(Store { init: p.init.clone(), segs, next_push: p.start_segment + 1 }));
        let streamer = {
            let (client, feed, pl, store) = (client.cloned(), feed.clone(), p.playlist.clone(), store.clone());
            let (track_id, mut i) = (track.id, p.start_segment + 1);
            std::thread::spawn(move || -> Result<()> {
                // No client (a warm-up seed): nothing more to fetch.
                let Some(client) = client.filter(|_| i < pl.segments.len()) else {
                    feed.end(0);
                    return Ok(());
                };
                while i < pl.segments.len() {
                    let last = (i + SEGMENTS_PER_FETCH).min(pl.segments.len()) - 1;
                    trace!("fetch segments {i}..={last} begins");
                    let bytes = client.get_range(&pl.file, pl.segments[i].offset, pl.end_of(last) - 1)?;
                    let outs = reader.push(&bytes); // the streamer's reader keeps its sequential state
                    let mut st = store.lock().unwrap_or_else(|e| e.into_inner());
                    for j in i..=last {
                        let from = (pl.segments[j].offset - pl.segments[i].offset) as usize;
                        let to = (from + pl.segments[j].len as usize).min(bytes.len());
                        st.segs[j] = Some(Arc::new(bytes[from.min(to)..to].to_vec()));
                    }
                    let mut n = 0;
                    if st.next_push == i {
                        for o in outs {
                            if let Output::Sample(id, s) = o {
                                if id == track_id {
                                    feed.push(0, s);
                                    n += 1;
                                }
                            }
                        }
                        st.next_push = last + 1;
                        if st.next_push == pl.segments.len() {
                            feed.end(0);
                        }
                    }
                    drop(st);
                    trace!("fetch segments {i}..={last} done: {} KB, {n} samples pushed", bytes.len() / 1024);
                    i = last + 1;
                }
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
            store,
            playlist: p.playlist.clone(),
            track_id: track.id,
            started_audio: false,
            playing: autoplay,
        })
    }

    /// Engine events since the last call, without blocking.
    pub fn poll(&mut self) -> Vec<TrackEvent> {
        let mut out = Vec::new();
        while let Ok((e, p1, p2)) = self.events.try_recv() {
            trace!("{} event {} ({e}) {p1:#x} {p2:#x}; queue: {}", self.catalog_id, event_name(e as i32), self._feed.describe());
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

    /// Seeks to `position` seconds. A far seek (over [`SEEK_REFILL_OVER`]) whose target segment
    /// is downloaded re-fills the source from that segment, so the decoder starts right at the
    /// target instead of decoding and discarding everything in between.
    pub fn seek(&self, position: f64) -> Result<()> {
        let target = position.clamp(0.0, self.duration.max(0.0));
        if (target - self.position()).abs() > SEEK_REFILL_OVER {
            self.refill_from(target);
        }
        // SAFETY: plain call on our engine.
        Ok(unsafe { self.engine.SetCurrentTime(target) }?)
    }

    /// Replaces the source's queue with the samples from `target` on (from stored segment bytes,
    /// re-parsed after the init segment). Does nothing when the target segment is not downloaded
    /// yet: the seek then works the slow way.
    fn refill_from(&self, target: f64) {
        let started = Instant::now();
        let k = self.playlist.segment_at(target);
        let mut st = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if st.segs.get(k).is_none_or(|s| s.is_none()) {
            return;
        }
        let cutoff = (target * 10_000_000.0) as i64;
        let mut reader = SampleReader::new();
        let _ = reader.push(&st.init);
        self._feed.flush();
        let (mut j, mut n) = (k, 0usize);
        while let Some(Some(bytes)) = st.segs.get(j) {
            for o in reader.push(bytes) {
                if let Output::Sample(id, s) = o {
                    // Audio samples are all independently decodable: drop the ones that end
                    // before the target.
                    if id == self.track_id && s.time + s.duration > cutoff {
                        self._feed.push(0, s);
                        n += 1;
                    }
                }
            }
            j += 1;
        }
        st.next_push = j;
        if j == st.segs.len() {
            self._feed.end(0);
        }
        trace!(
            "{} far seek to {target:.1} s: refilled from segment {k} ({n} samples, {} segments) in {} ms",
            self.catalog_id,
            j - k,
            started.elapsed().as_millis()
        );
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
    let mut track = Track::start(Some(client), drm, p, volume, 0.0, true, None)?;
    eprintln!("  pipeline built at {} ms", t0.elapsed().as_millis());
    let meter = crate::meter::Meter::open().ok();
    let (mut peak, mut last_report, started) = (0f32, Instant::now(), Instant::now());
    let mut last_desc = String::new();
    loop {
        if tracing() {
            let d = track._feed.describe();
            if d != last_desc {
                trace!("queue: {d}  (clock {:.3} s)", track.position());
                last_desc = d;
            }
        }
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
        std::thread::sleep(Duration::from_millis(if tracing() { 10 } else { 50 }));
    }
}

/// Tears a track down on a thread of its own. Shutting a protected Media Engine down sometimes
/// blocks for about half a second (measured: 24 ms or ~540 ms), which must never delay the next
/// track. The track is silenced first, so nothing overlaps audibly.
pub fn retire(track: Track) {
    let _ = track.set_volume(0.0);
    struct Retiring(Track);
    // SAFETY: the Media Engine and the PlayReady session are free-threaded Media Foundation
    // objects; the retiring thread joins the multithreaded apartment before releasing them.
    unsafe impl Send for Retiring {}
    impl Retiring {
        // A by-value method makes the closure capture the whole (Send) wrapper: destructuring
        // inside the closure would capture just the field (Rust 2021 disjoint captures).
        fn into_inner(self) -> Track {
            self.0
        }
    }
    let retiring = Retiring(track);
    let _ = std::thread::Builder::new().name("retire".into()).spawn(move || {
        am_media::win::ensure_com();
        let t = retiring.into_inner();
        let started = Instant::now();
        let id = t.catalog_id.clone();
        drop(t);
        trace!("{id} retired in {} ms (off the main thread)", started.elapsed().as_millis());
    });
}

/// Where the warm-up seed lives: the encrypted init and first segment of a recently prepared
/// track (unplayable without a license, which is never stored).
fn seed_dir() -> std::path::PathBuf {
    crate::apple::cache_dir().join("warm-seed")
}
/// A seed is refreshed after this long.
const SEED_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Keeps a prepared track's encrypted bytes as the warm-up seed (once a week at most), on a
/// thread of its own.
pub fn save_seed(p: &Prepared) {
    if p.start_segment != 0 {
        return;
    }
    let dir = seed_dir();
    let fresh = std::fs::metadata(dir.join("segment.bin"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < SEED_MAX_AGE);
    if fresh {
        return;
    }
    let (init, first) = (p.init.clone(), p.first.clone());
    let _ = std::thread::Builder::new().name("seed".into()).spawn(move || {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("init.bin"), &init);
        let _ = std::fs::write(dir.join("segment.bin"), &first);
    });
}

/// The warm-up seed as a track to start with no network and no license: Windows' protected path
/// does all of its one-time set-up for it (measured: a licensed play right after starts in about
/// 0.3 s, against 2.5 to 5.7 s cold), then the pipeline fails for want of a key, as intended.
pub fn load_seed(drm: &Drm) -> Option<Prepared> {
    let dir = seed_dir();
    let init = std::fs::read(dir.join("init.bin")).ok().filter(|b| !b.is_empty())?;
    let first = std::fs::read(dir.join("segment.bin")).ok().filter(|b| !b.is_empty())?;
    let playlist = MediaPlaylist {
        file: String::new(),
        key_uri: String::new(),
        key_id: [0; 16],
        init: crate::hls::Segment { duration: 0.0, offset: 0, len: init.len() as u64 },
        segments: vec![crate::hls::Segment { duration: 10.0, offset: init.len() as u64, len: first.len() as u64 }],
    };
    let (tx, _events) = mpsc::channel();
    let session = playready::session(&drm.cdm, tx).ok()?; // no request: no license, by design
    Some(Prepared {
        catalog_id: "seed".into(),
        playlist,
        license: License { session },
        init,
        start_segment: 0,
        first,
        prepared_at: Instant::now(),
        lookup_ms: 0,
        license_ms: 0,
        bytes_ms: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::is_no_license;

    #[test]
    fn the_seed_warm_ups_expected_end_is_told_apart_from_real_failures() {
        // As the engine logs them.
        assert!(is_no_license(r#"media engine error code 3 (Err(Error { code: HRESULT(0x8004B896), message: "" }))"#));
        assert!(!is_no_license(r#"media engine error code 4 (Err(Error { code: HRESULT(0xC00D36FA), message: "Activate failed to create mediasink." }))"#));
        assert!(!is_no_license("media engine error unknown"));
    }
}
