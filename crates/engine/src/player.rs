//! Tracks through the protected Media Foundation pipeline, in two steps:
//!
//! - [`prepare`]: stream lookup, license and the first audio bytes (all network), safe to run on
//!   a worker thread ahead of time. This is what prefetching keeps warm.
//! - [`Track::start`]: the protected source fed with still-encrypted AAC samples and a protected
//!   Media Engine on it; the rest of the file streams in behind playback.
//!
//! Radio (crate::radio) goes the same way: an episode is a song whose segments are files of their
//! own, and a live station's streamer reads its playlist again as it goes ([`live_streamer`]).
//! Radio streams count their sample times from when they began: they are moved to start at 0:00.

use crate::apple::Client;
use crate::drm::{Drm, License};
use crate::fatal::{check_token, Call};
use crate::hls::{self, MediaPlaylist};
use crate::radio::{self, Live};
use prestissimo_media::fmp4::{Output, Sample, SampleReader};
use prestissimo_media::win::{playready, protected_source};
use anyhow::{anyhow, Context, Result};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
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

/// Pauses after the first, second and third failed try of a segment download; later pauses
/// double from 4 s up to [`RETRY_PAUSE_MAX`]. Each try is bounded by the HTTP client's 30 s
/// timeout.
const QUICK_RETRY_PAUSES: [Duration; 3] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2)];
const RETRY_PAUSE_MAX: Duration = Duration::from_secs(30);
/// A download that failed this many tries in a row is stalled: the song stops with its error once
/// playback reaches the audio still missing (see [`at_gap`]), and not before. Until then the
/// audio already downloaded plays on and the download keeps trying, so a network drop shorter
/// than what is buffered costs nothing.
const TRIES_BEFORE_STALL: usize = 4;
/// Playback this close to the end of the audio in the source is at the gap.
const GAP_MARGIN: f64 = 0.5;
/// A radio episode (an hour or more) is not downloaded whole as a song is: its streamer stays at
/// most this many seconds of audio ahead of playback ([`read_ahead_rest`]) ...
const EPISODE_AHEAD: f64 = 120.0;
/// ... and, once there, rests until about this much is left (at the pace of playback).
const EPISODE_LOW: f64 = 60.0;

/// A track's downloaded segment bytes (kept so a far seek can re-parse from its target) and the
/// next segment whose samples go into the source. The streamer and seeks share it under one
/// lock, so their pushes never interleave out of order.
struct Store {
    init: Vec<u8>,
    segs: Vec<Option<Arc<Vec<u8>>>>,
    next_push: usize,
    /// The latest error of a download that keeps failing ([`TRIES_BEFORE_STALL`] tries in a row)
    /// while the streamer keeps trying; cleared when a try works. [`Track::poll`] reports it once
    /// playback reaches the gap.
    stalled: Option<String>,
    /// Set when the track is torn down: the streamer stops fetching.
    closed: bool,
    /// A live track: seconds of audio in the source so far (its gap, see [`at_gap`]).
    live_until: Option<f64>,
    /// A live track: the licenses of the keys its stream moved on to (kept while it plays).
    licenses: Vec<License>,
    /// Bumped by a seek and by the engine running short of samples: wakes a resting streamer.
    nudges: u64,
}

/// The [`Store`] of a track, and the signal that wakes a streamer pausing between tries when the
/// track is torn down.
struct Download {
    store: Mutex<Store>,
    closed: Condvar,
}

impl Download {
    fn lock(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_open(&self) -> bool {
        !self.lock().closed
    }

    /// Waits `d`, or less when the track is torn down meanwhile: false once it is.
    fn pause(&self, d: Duration) -> bool {
        let st = self.lock();
        let (st, _) = self.closed.wait_timeout_while(st, d, |s| !s.closed).unwrap_or_else(|e| e.into_inner());
        !st.closed
    }

    fn close(&self) {
        self.lock().closed = true;
        self.closed.notify_all();
    }

    /// Rests `d`, or less when the track is torn down or [`Download::nudge`]d meanwhile: false once
    /// it is torn down.
    fn rest(&self, d: Duration) -> bool {
        let st = self.lock();
        let seen = st.nudges;
        let (st, _) = self.closed.wait_timeout_while(st, d, |s| !s.closed && s.nudges == seen).unwrap_or_else(|e| e.into_inner());
        !st.closed
    }

    /// Wakes a resting streamer (a seek, or the engine waiting for samples).
    fn nudge(&self) {
        self.lock().nudges += 1;
        self.closed.notify_all();
    }
}

/// How long an episode's streamer rests before fetching more, with `queued` seconds of audio
/// waiting in the source: not at all below [`EPISODE_AHEAD`]; else until playback, at its own pace,
/// would bring it down to [`EPISODE_LOW`]. A seek or the engine running short wakes it sooner
/// ([`Download::nudge`]), so a pause in playback costs nothing but a wake now and then.
fn read_ahead_rest(queued: f64) -> Option<Duration> {
    (queued.is_finite() && queued >= EPISODE_AHEAD).then(|| Duration::from_secs_f64(queued - EPISODE_LOW))
}

/// The pause after `failures` failed tries in a row: 0.5, 1 and 2 s, then 4, 8, 16 s and 30 s
/// from then on.
fn retry_pause(failures: usize) -> Duration {
    match QUICK_RETRY_PAUSES.get(failures.saturating_sub(1)) {
        Some(p) => *p,
        None => {
            let doublings = (failures - QUICK_RETRY_PAUSES.len()).min(16) as u32;
            Duration::from_secs(2u64 << doublings).min(RETRY_PAUSE_MAX)
        }
    }
}

/// Runs `fetch` until it succeeds. After each failed try it pauses `pause_after(failures)`
/// through `pause`, which returns false once nobody needs the result (the last error then comes
/// back); from the `stall_after`-th failure in a row on, `stalled` hears each error.
fn fetch_until<T>(
    pause_after: impl Fn(usize) -> Duration,
    stall_after: usize,
    pause: impl Fn(Duration) -> bool,
    mut stalled: impl FnMut(&anyhow::Error),
    mut fetch: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut failures = 0;
    loop {
        let e = match fetch() {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        failures += 1;
        if failures >= stall_after {
            stalled(&e);
        }
        if !pause(pause_after(failures)) {
            return Err(e);
        }
    }
}

/// Whether playback has reached the gap in a stalled download: it is at the end of the audio in
/// the source (`audio_until` seconds into the song), or the media engine said it waits for data.
fn at_gap(position: f64, audio_until: f64, waiting: bool) -> bool {
    waiting || position + GAP_MARGIN >= audio_until
}

/// `PRESTISSIMO_TRACE=1`: millisecond-stamped diagnostics on stderr (events, fetches, source queue).
pub fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PRESTISSIMO_TRACE").is_some())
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
    /// A live radio station: how its stream goes on (see crate::radio). None for songs and
    /// episodes.
    pub live: Option<Live>,
    /// Sample times are moved so the stream starts at 0:00 (radio streams count from when they
    /// began).
    pub rebase: bool,
}

// SAFETY: the only non-Send field is the license's PlayReady session, a free-threaded Media
// Foundation object; every engine thread joins the multithreaded apartment (`ensure_com`).
unsafe impl Send for Prepared {}

/// Stream lookup, license and the first audio bytes for one track, starting at `position` s.
pub fn prepare(client: &Client, drm: &Drm, catalog_id: &str, position: f64) -> Result<Prepared> {
    let t0 = Instant::now();
    let assets = client.web_playback(catalog_id).map_err(|e| check_token(e, Call::WebPlayback))?;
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
        live: None,
        rebase: false,
    })
}

/// A sample moved `base` (100 ns units) earlier.
fn shifted(mut s: Sample, base: i64) -> Sample {
    if base != 0 {
        s.time -= base;
        s.decode -= base;
    }
    s
}

/// Where each of segments `i..=last` lies in one range request for them (offset from the first
/// one's start, length): a song's segments are byte ranges of one file.
fn range_spans(pl: &MediaPlaylist, i: usize, last: usize) -> Vec<(usize, usize)> {
    (i..=last).map(|j| ((pl.segments[j].offset - pl.segments[i].offset) as usize, pl.segments[j].len as usize)).collect()
}

/// Segments `i..=last` in one piece, and where each lies in it: one range request for a song's
/// file, a request per file for a radio episode's.
fn fetch_run(client: &Client, pl: &MediaPlaylist, i: usize, last: usize) -> Result<(Vec<u8>, Vec<(usize, usize)>)> {
    if pl.urls.is_empty() {
        let bytes = client.get_range(&pl.file, pl.segments[i].offset, pl.end_of(last) - 1)?;
        return Ok((bytes, range_spans(pl, i, last)));
    }
    let (mut bytes, mut spans) = (Vec::new(), Vec::new());
    for j in i..=last {
        let s = &pl.segments[j];
        let part = radio::Part { url: pl.urls[j].clone(), range: (s.len > 0).then_some((s.offset, s.len)) };
        let b = radio::fetch_part(client, &part)?;
        spans.push((bytes.len(), b.len()));
        bytes.extend_from_slice(&b);
    }
    Ok((bytes, spans))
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

/// What a listener should read for the Windows audio errors that have a plain cause; None for
/// everything else (the message stays as it is).
pub fn plain_error(message: &str) -> Option<&'static str> {
    // MF_E_NO_AUDIO_PLAYBACK_DEVICE, MF_E_AUDIO_PLAYBACK_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED.
    if message.contains("0xC00D36FA") {
        Some("No speakers or headphones are connected. Plug some in (or wake a monitor with speakers) and play the song again.")
    } else if message.contains("0xC00D36FB") {
        Some("Another app has the speakers to itself. Close it (or turn off its exclusive mode) and play the song again.")
    } else if message.contains("0x88890004") {
        Some("The speakers or headphones were disconnected. Connect them and play the song again.")
    } else {
        None
    }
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
    download: Arc<Download>,
    playlist: MediaPlaylist,
    track_id: u32,
    started_audio: bool,
    playing: bool,
    /// The media engine said it waits for data, and has not played since.
    waiting: bool,
    /// A live radio station: no seeking, no end, no duration.
    live: bool,
    /// How far sample times were moved (see [`shifted`]).
    base: i64,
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
        // A radio stream's first sample goes where its segment starts (live: at 0:00).
        let live = p.live.is_some();
        let position = if live { 0.0 } else { position };
        let base = if p.rebase {
            let first_time = outs.iter().find_map(|o| match o {
                Output::Sample(id, s) if *id == track.id => Some(s.time),
                _ => None,
            });
            let origin = if live { 0.0 } else { p.playlist.start_of(p.start_segment) };
            first_time.map_or(0, |t| t - (origin * 10_000_000.0) as i64)
        } else {
            0
        };
        let mut first_until = None;
        let trust = Arc::new(protected_source::Trust::new(drm.cdm.clone()));
        let default_key_id = (p.playlist.key_id != [0; 16]).then_some(p.playlist.key_id);
        let spec = protected_source::StreamSpec { media_type, protected: track.encryption.is_some(), default_key_id };
        let (source, feed) = protected_source::create(vec![spec], trust).context("protected source")?;
        let mut first_n = 0;
        for o in outs {
            if let Output::Sample(id, s) = o {
                if id == track.id {
                    let s = shifted(s, base);
                    first_until = Some(s.time + s.duration);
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
        // The streamer wakes the caller too, when it gives up on the rest of the song.
        let stream_wake = wake.clone();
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
        let download = Arc::new(Download {
            store: Mutex::new(Store {
                init: p.init.clone(),
                segs,
                next_push: p.start_segment + 1,
                stalled: None,
                closed: false,
                live_until: first_until.filter(|_| live).map(|t| t as f64 / 10_000_000.0),
                licenses: Vec::new(),
                nudges: 0,
            }),
            closed: Condvar::new(),
        });
        let streamer = if let Some(live) = p.live {
            let (client, feed, dl, wake) = (client.cloned(), feed.clone(), download.clone(), stream_wake.clone());
            let track_id = track.id;
            std::thread::spawn(move || -> Result<()> {
                match client {
                    Some(client) => live_streamer(&client, &feed, reader, track_id, base, first_until, &dl, live, wake),
                    None => {
                        feed.end(0);
                        Ok(())
                    }
                }
            })
        } else {
            let (client, feed, pl, dl) = (client.cloned(), feed.clone(), p.playlist.clone(), download.clone());
            let (track_id, mut i) = (track.id, p.start_segment + 1);
            // A radio episode (a file per segment): only so far ahead of playback.
            let bounded = !pl.urls.is_empty();
            std::thread::spawn(move || -> Result<()> {
                // No client (a warm-up seed): nothing more to fetch.
                let Some(client) = client.filter(|_| i < pl.segments.len()) else {
                    feed.end(0);
                    return Ok(());
                };
                while i < pl.segments.len() {
                    if !dl.is_open() {
                        return Ok(()); // the track is gone: nobody needs the rest
                    }
                    if bounded {
                        if let Some(rest) = read_ahead_rest(feed.queued_duration(0) as f64 / 10_000_000.0) {
                            trace!("episode read-ahead full: resting {:.0} s", rest.as_secs_f64());
                            if !dl.rest(rest) {
                                return Ok(());
                            }
                            continue;
                        }
                    }
                    let last = (i + SEGMENTS_PER_FETCH).min(pl.segments.len()) - 1;
                    trace!("fetch segments {i}..={last} begins");
                    // Tries until it works or the track is torn down; a stall is only noted here
                    // (see TRIES_BEFORE_STALL), and the track reports it at the gap.
                    let fetched = fetch_until(
                        retry_pause,
                        TRIES_BEFORE_STALL,
                        |d| dl.pause(d),
                        |e| {
                            let first = {
                                let mut st = dl.lock();
                                let first = st.stalled.is_none();
                                st.stalled = Some(format!("downloading the song failed: {e:#}"));
                                first
                            };
                            if first {
                                eprintln!("downloading segments {i}..={last} keeps failing (trying on): {e:#}");
                                if let Some(w) = &stream_wake {
                                    w();
                                }
                            }
                        },
                        || fetch_run(&client, &pl, i, last),
                    );
                    let Ok((bytes, spans)) = fetched else {
                        return Ok(()); // torn down while trying: nobody needs the rest
                    };
                    let outs = reader.push(&bytes); // the streamer's reader keeps its sequential state
                    let mut st = dl.lock();
                    st.stalled = None;
                    for (k, (from, len)) in spans.into_iter().enumerate() {
                        let to = (from + len).min(bytes.len());
                        st.segs[i + k] = Some(Arc::new(bytes[from.min(to)..to].to_vec()));
                    }
                    let mut n = 0;
                    if st.next_push == i {
                        for o in outs {
                            if let Output::Sample(id, s) = o {
                                if id == track_id {
                                    feed.push(0, shifted(s, base));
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
            duration: if live { 0.0 } else { p.playlist.duration() },
            engine,
            events,
            _license: p.license,
            _feed: feed,
            _streamer: streamer,
            download,
            playlist: p.playlist.clone(),
            track_id: track.id,
            started_audio: false,
            playing: autoplay,
            waiting: false,
            live,
            base,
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
                self.waiting = false;
                out.push(TrackEvent::Playing { first: !std::mem::replace(&mut self.started_audio, true) });
            } else if e == MF_MEDIA_ENGINE_EVENT_PAUSE {
                self.playing = false;
                out.push(TrackEvent::Paused);
            } else if e == MF_MEDIA_ENGINE_EVENT_ENDED {
                self.playing = false;
                out.push(TrackEvent::Ended);
            } else if e == MF_MEDIA_ENGINE_EVENT_WAITING {
                self.waiting = true;
                // An episode's streamer resting on a full read-ahead fetches on at once.
                self.download.nudge();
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
        // The rest of the song keeps failing to download: once playback reaches the audio still
        // missing it would wait there for good, so the song stops with the error then (and only
        // then: what is downloaded plays to its end first, in case the download recovers).
        let stalled = {
            let st = self.download.lock();
            st.stalled.clone().map(|m| (m, st.next_push, st.live_until))
        };
        if let Some((m, next_push, live_until)) = stalled {
            let audio_until = if self.live { live_until.unwrap_or(0.0) } else { self.playlist.start_of(next_push) };
            if at_gap(self.position(), audio_until, self.waiting) {
                self.download.lock().stalled = None;
                self.playing = false;
                out.push(TrackEvent::Error(m));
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
        if self.live {
            return Ok(()); // a live broadcast plays on where it is
        }
        let target = position.clamp(0.0, self.duration.max(0.0));
        if (target - self.position()).abs() > SEEK_REFILL_OVER {
            self.refill_from(target);
        }
        // SAFETY: plain call on our engine.
        unsafe { self.engine.SetCurrentTime(target) }?;
        // The source's queue changed: an episode's resting streamer looks again.
        self.download.nudge();
        Ok(())
    }

    /// Replaces the source's queue with the samples from `target` on (from stored segment bytes,
    /// re-parsed after the init segment). Does nothing when the target segment is not downloaded
    /// yet: the seek then works the slow way.
    fn refill_from(&self, target: f64) {
        let started = Instant::now();
        let k = self.playlist.segment_at(target);
        let mut st = self.download.lock();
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
                    let s = shifted(s, self.base);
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
        // The streamer stops, at once even while it pauses between tries.
        self.download.close();
        // SAFETY: tearing down our own engine; the license drops after it.
        unsafe {
            let _ = self.engine.Pause();
            let _ = self.engine.Shutdown();
        }
    }
}

/// A live radio track's streamer: reads its stream's playlist again as it goes (see crate::radio)
/// and feeds the samples of every segment after the last one played, licensing a key the stream
/// moves on to and reading an init segment it moves on to first, until the track is torn down or
/// the broadcast ends. A download that keeps failing is noted as a stall, as for songs: what is
/// buffered plays out first, and the track stops at the gap only if it does not come back.
///
/// Its sample times are moved by `base` to start at 0:00. After a discontinuity (a segment marked
/// `EXT-X-DISCONTINUITY`, a new init segment, or sample times that jump) the stream's own times
/// start afresh, so `base` is worked out again there ([`radio::rebase`]): the feed's timeline goes
/// on from the end of the last sample fed (`fed_until`, the first segment's end at the start).
#[allow(clippy::too_many_arguments)]
fn live_streamer(
    client: &Client,
    feed: &protected_source::Feed,
    mut reader: SampleReader,
    track_id: u32,
    mut base: i64,
    mut fed_until: Option<i64>,
    dl: &Download,
    mut live: Live,
    wake: Option<Waker>,
) -> Result<()> {
    prestissimo_media::win::ensure_com();
    let stall = |e: &anyhow::Error| {
        let first = {
            let mut st = dl.lock();
            let first = st.stalled.is_none();
            st.stalled = Some(format!("the live stream stopped coming: {e:#}"));
            first
        };
        if first {
            eprintln!("the live stream keeps failing (trying on): {e:#}");
            if let Some(w) = &wake {
                w();
            }
        }
    };
    loop {
        if !dl.is_open() {
            return Ok(());
        }
        let Ok(text) = fetch_until(retry_pause, TRIES_BEFORE_STALL, |d| dl.pause(d), &stall, || client.get_text(&live.media_url)) else {
            return Ok(()); // torn down
        };
        let pl = match radio::parse_stream(&text, &live.media_url) {
            Ok(pl) => pl,
            Err(e) => {
                stall(&e);
                if !dl.pause(radio::live_refresh(0.0, false)) {
                    return Ok(());
                }
                continue;
            }
        };
        let (first, behind) = radio::live_new(&pl, live.next_seq);
        if behind {
            eprintln!("the live stream moved on past segment {}: going on from {}", live.next_seq, pl.media_sequence);
        }
        let news = first < pl.segments.len();
        for seg in &pl.segments[first..] {
            if !dl.is_open() {
                return Ok(());
            }
            if let Some(key) = seg.key.map(|k| &pl.keys[k]) {
                if !live.keys.contains(&key.uri) {
                    match (live.relicense)(key) {
                        Ok(lic) => {
                            dl.lock().licenses.push(lic);
                            live.keys.push(key.uri.clone());
                        }
                        Err(e) => {
                            // What is buffered plays out; the track stops at the gap (Track::poll).
                            dl.lock().stalled = Some(format!("licensing the stream's next key failed: {e:#}"));
                            if let Some(w) = &wake {
                                w();
                            }
                            return Ok(());
                        }
                    }
                }
            }
            let init = &pl.inits[seg.init];
            let mut new_timeline = seg.discontinuity;
            if *init != live.init {
                let Ok(bytes) = fetch_until(retry_pause, TRIES_BEFORE_STALL, |d| dl.pause(d), &stall, || radio::fetch_part(client, init)) else {
                    return Ok(());
                };
                let _ = reader.push(&bytes);
                live.init = init.clone();
                new_timeline = true;
            }
            let Ok(bytes) = fetch_until(retry_pause, TRIES_BEFORE_STALL, |d| dl.pause(d), &stall, || radio::fetch_part(client, &seg.part)) else {
                return Ok(());
            };
            let mut until = None;
            let mut first = true;
            for o in reader.push(&bytes) {
                if let Output::Sample(id, s) = o {
                    if id == track_id {
                        if std::mem::take(&mut first) {
                            let was = base;
                            base = radio::rebase(base, s.time, fed_until, new_timeline);
                            if base != was {
                                eprintln!("the live stream's times started afresh at segment {}: going on from {:.1} s", seg.seq, fed_until.unwrap_or(0) as f64 / 1e7);
                            }
                        }
                        let s = shifted(s, base);
                        until = Some(s.time + s.duration);
                        feed.push(0, s);
                    }
                }
            }
            if until.is_some() {
                fed_until = until;
            }
            live.next_seq = seg.seq + 1;
            let mut st = dl.lock();
            st.stalled = None;
            if let Some(u) = until {
                st.live_until = Some(u as f64 / 10_000_000.0);
            }
            drop(st);
            trace!("live segment {} fed ({} KB)", seg.seq, bytes.len() / 1024);
        }
        if pl.ended {
            feed.end(0);
            return Ok(());
        }
        if !dl.pause(radio::live_refresh(pl.target_duration, news)) {
            return Ok(());
        }
    }
}

/// The `play` command: prepare, start, and run until the end or `limit`.
pub fn play_once(client: &Client, drm: &Arc<Drm>, catalog_id: &str, volume: f64, limit: Option<Duration>) -> Result<()> {
    let t0 = Instant::now();
    // A live station or an episode (`ra.` ids) through the radio path.
    let p = if crate::apple::radio::is_radio_id(catalog_id) {
        radio::prepare(client, drm, catalog_id, 0.0)?
    } else {
        prepare(client, drm, catalog_id, 0.0)?
    };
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
        prestissimo_media::win::ensure_com();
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
    if p.start_segment != 0 || p.rebase {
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
        urls: Vec::new(),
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
        live: None,
        rebase: false,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        at_gap, fetch_until, is_no_license, plain_error, range_spans, read_ahead_rest, retry_pause, shifted, Download, Store, EPISODE_AHEAD, EPISODE_LOW,
        RETRY_PAUSE_MAX, TRIES_BEFORE_STALL,
    };
    use std::cell::Cell;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    fn download() -> Arc<Download> {
        Arc::new(Download {
            store: Mutex::new(Store { init: Vec::new(), segs: Vec::new(), next_push: 0, stalled: None, closed: false, live_until: None, licenses: Vec::new(), nudges: 0 }),
            closed: Condvar::new(),
        })
    }

    #[test]
    fn a_download_that_fails_for_a_while_recovers_and_the_song_plays_on() {
        // The network is gone for 300 ms, then back: the download stalls (the track notes it,
        // reporting it only should playback reach the gap) and then goes on by itself.
        let schedule = |failures: usize| Duration::from_millis(10 << failures.min(3));
        let tries = Cell::new(0);
        let stalls = Cell::new(0);
        let t = Instant::now();
        let r = fetch_until(
            schedule,
            TRIES_BEFORE_STALL,
            |d| {
                std::thread::sleep(d);
                true
            },
            |e| {
                assert!(e.to_string().contains("no route"), "{e}");
                stalls.set(stalls.get() + 1);
            },
            || {
                tries.set(tries.get() + 1);
                if t.elapsed() < Duration::from_millis(300) { anyhow::bail!("no route to host") } else { Ok(7) }
            },
        );
        let took = t.elapsed();
        assert_eq!(r.unwrap(), 7);
        assert!(tries.get() > TRIES_BEFORE_STALL, "{} tries", tries.get());
        assert_eq!(stalls.get(), tries.get() - TRIES_BEFORE_STALL, "every failure from the stall on is noted");
        assert!(took < Duration::from_millis(300) + schedule(9) + Duration::from_millis(250), "recovered only after {took:?}");

        // A success before the stall notes nothing.
        let (tries, stalls) = (Cell::new(0), Cell::new(0));
        let r = fetch_until(schedule, TRIES_BEFORE_STALL, |_| true, |_| stalls.set(stalls.get() + 1), || {
            tries.set(tries.get() + 1);
            if tries.get() < 2 { anyhow::bail!("blip") } else { Ok(8) }
        });
        assert_eq!((r.unwrap(), tries.get(), stalls.get()), (8, 2, 0));
    }

    #[test]
    fn an_episode_downloads_only_so_far_ahead_of_playback() {
        // Under the bound: fetch on. At it: rest until playback would bring it down to the low mark.
        assert_eq!(read_ahead_rest(0.0), None);
        assert_eq!(read_ahead_rest(EPISODE_AHEAD - 0.1), None);
        assert_eq!(read_ahead_rest(EPISODE_AHEAD), Some(Duration::from_secs_f64(EPISODE_AHEAD - EPISODE_LOW)));
        assert_eq!(read_ahead_rest(600.0), Some(Duration::from_secs_f64(600.0 - EPISODE_LOW)));
        assert_eq!(read_ahead_rest(f64::NAN), None, "a queue that cannot be measured never stops the download");
        // A 4-hour episode at 256 kbps is about 460 MB; the bound keeps what waits in the source
        // to about 4 MB (two minutes).
        let ahead_bytes = (EPISODE_AHEAD * 256_000.0 / 8.0) as u64;
        assert!(ahead_bytes < 5_000_000, "{ahead_bytes}");

        // A resting streamer wakes at once for a seek (or the engine running short) ...
        let dl = download();
        let rester = {
            let dl = dl.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                let open = dl.rest(Duration::from_secs(3600));
                (open, t.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        dl.nudge();
        let (open, took) = rester.join().unwrap();
        assert!(open, "still open");
        assert!(took < Duration::from_secs(5), "woken after {took:?}");
        // ... and for the track torn down, which it reports.
        let rester = {
            let dl = dl.clone();
            std::thread::spawn(move || dl.rest(Duration::from_secs(3600)))
        };
        std::thread::sleep(Duration::from_millis(50));
        dl.close();
        assert!(!rester.join().unwrap(), "torn down");
        // A rest nobody wakes ends with its time, the track still open.
        assert!(download().rest(Duration::from_millis(5)));
    }

    #[test]
    fn a_track_torn_down_stops_its_download_at_once() {
        // Told while pausing an hour between tries: the pause ends within moments.
        let dl = download();
        let closer = {
            let dl = dl.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                dl.close();
            })
        };
        let t = Instant::now();
        let tries = Cell::new(0);
        let r: anyhow::Result<()> = fetch_until(|_| Duration::from_secs(3600), TRIES_BEFORE_STALL, |d| dl.pause(d), |_| {}, || {
            tries.set(tries.get() + 1);
            anyhow::bail!("offline")
        });
        closer.join().unwrap();
        assert!(r.is_err());
        assert_eq!(tries.get(), 1);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(!dl.is_open());
        // Already torn down: no pause at all.
        let t = Instant::now();
        assert!(!dl.pause(Duration::from_secs(3600)));
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn the_song_stops_only_once_playback_reaches_the_missing_audio() {
        // 60 s of audio in the source, the download stalled behind it.
        assert!(!at_gap(10.0, 60.0, false), "buffered audio plays on");
        assert!(!at_gap(59.0, 60.0, false));
        assert!(at_gap(59.6, 60.0, false), "at the gap");
        assert!(at_gap(61.0, 60.0, false), "a seek past the audio there is");
        assert!(at_gap(12.0, 60.0, true), "the media engine waits for data");
    }

    #[test]
    fn a_songs_segments_are_cut_from_one_range_and_radio_samples_start_at_zero() {
        use crate::hls::{MediaPlaylist, Segment};
        let seg = |offset, len| Segment { duration: 10.0, offset, len };
        let pl = MediaPlaylist {
            file: "f".into(),
            key_uri: String::new(),
            key_id: [0; 16],
            init: seg(0, 100),
            segments: vec![seg(100, 50), seg(150, 70), seg(220, 30)],
            urls: Vec::new(),
        };
        assert_eq!(range_spans(&pl, 1, 2), [(0, 70), (70, 30)]);
        assert_eq!(range_spans(&pl, 0, 2), [(0, 50), (50, 70), (120, 30)]);
        // A live stream's sample at 48.5 million seconds plays at 0:00.
        let base = 485_000_000_000_000i64;
        let s = prestissimo_media::fmp4::Sample { data: vec![1], time: base + 230_000, duration: 230_000, decode: base + 230_000, key: true, encryption: None };
        let moved = shifted(s.clone(), base);
        assert_eq!((moved.time, moved.decode, moved.duration), (230_000, 230_000, 230_000));
        assert_eq!(shifted(s.clone(), 0), s, "songs are not moved");
    }

    #[test]
    fn the_retry_pauses_are_quick_first_then_capped() {
        let pauses: Vec<u64> = (1..=9).map(|n| retry_pause(n).as_millis() as u64).collect();
        assert_eq!(pauses, vec![500, 1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]);
        assert_eq!(retry_pause(usize::MAX), RETRY_PAUSE_MAX);
    }

    #[test]
    fn budget_a_long_outage_costs_few_tries_and_is_noted_within_seconds() {
        // Largest plausible input: the network gone for 90 minutes (a long mix played offline)
        // with every try failing at once, on a virtual clock run against the wall clock.
        let outage = Duration::from_secs(90 * 60);
        let clock = Cell::new(Duration::ZERO);
        let tries = Cell::new(0usize);
        let stalled_at = Cell::new(None::<Duration>);
        let t = Instant::now();
        let r = fetch_until(
            retry_pause,
            TRIES_BEFORE_STALL,
            |d| {
                assert!(d <= RETRY_PAUSE_MAX);
                clock.set(clock.get() + d);
                true
            },
            |_| {
                if stalled_at.get().is_none() {
                    stalled_at.set(Some(clock.get()));
                }
            },
            || {
                tries.set(tries.get() + 1);
                if clock.get() < outage { anyhow::bail!("no route to host") } else { Ok(()) }
            },
        );
        let took = t.elapsed();
        assert!(r.is_ok());
        // Noted after the quick tries (3.5 s of pauses), so a song at the gap stops promptly.
        assert_eq!(stalled_at.get(), Some(Duration::from_millis(3500)));
        // At most one try per 30 s over the outage, plus the quick ones.
        assert!(tries.get() <= (outage.as_secs() / 30) as usize + 15, "{} tries", tries.get());
        assert!(clock.get() < outage + RETRY_PAUSE_MAX, "recovered {:?} after the outage", clock.get() - outage);
        assert!(took < Duration::from_millis(100), "{took:?}");
    }

    #[test]
    fn the_seed_warm_ups_expected_end_is_told_apart_from_real_failures() {
        // As the engine logs them.
        assert!(is_no_license(r#"media engine error code 3 (Err(Error { code: HRESULT(0x8004B896), message: "" }))"#));
        assert!(!is_no_license(r#"media engine error code 4 (Err(Error { code: HRESULT(0xC00D36FA), message: "Activate failed to create mediasink." }))"#));
        assert!(!is_no_license("media engine error unknown"));
        let no_output = r#"media engine error code 4 (Err(Error { code: HRESULT(0xC00D36FA), message: "Activate failed to create mediasink." }))"#;
        assert!(plain_error(no_output).is_some_and(|m| m.starts_with("No speakers or headphones")));
        assert!(plain_error("media engine error code 4 (HRESULT(0xC00D36FB))").is_some_and(|m| m.contains("Another app")));
        assert!(plain_error("render failed: HRESULT(0x88890004)").is_some_and(|m| m.contains("disconnected")));
        assert!(plain_error(r#"media engine error code 3 (HRESULT(0x8004B896))"#).is_none());
        assert!(plain_error("anything else").is_none());
    }
}
