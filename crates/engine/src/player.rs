//! One track through the protected Media Foundation pipeline: stream lookup, license and first
//! bytes in parallel, a protected source fed with still-encrypted AAC samples, and the rest of
//! the file streamed in behind playback.

use crate::apple::Client;
use crate::drm::Drm;
use crate::hls::{self, MediaPlaylist};
use am_media::fmp4::{Output, SampleReader};
use am_media::win::{playready, protected_source};
use anyhow::{anyhow, bail, Context, Result};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::BSTR;
use windows::Win32::Media::MediaFoundation::*;

/// Segments per range request once playback has started (~1.2 MB, ~30 s of audio).
const SEGMENTS_PER_FETCH: usize = 3;

pub struct Options {
    pub volume: f64,
    /// Stop after this long (None: play to the end).
    pub limit: Option<Duration>,
}

/// Milestones of one track start, measured from the moment play was asked for.
#[derive(Default, Debug)]
pub struct Timings {
    pub lookup: Duration,
    pub license: Duration,
    pub first_bytes: Duration,
    pub engine_ready: Duration,
    pub first_audio: Option<Duration>,
}

pub fn play(client: &Client, drm: &Drm, adam_id: &str, opts: &Options) -> Result<Timings> {
    let t0 = Instant::now();
    let mut timings = Timings::default();

    // 1. Where the audio is: the AES-CTR stream (PlayReady can only take CTR here).
    let assets = client.web_playback(adam_id)?;
    let asset = ["ctrp256", "ctrp64"]
        .iter()
        .find_map(|f| assets.iter().find(|a| a.flavor.ends_with(f)))
        .ok_or_else(|| anyhow!("no AES-CTR stream for this track (flavors: {:?})", assets.iter().map(|a| &a.flavor).collect::<Vec<_>>()))?;
    let pl: MediaPlaylist = hls::parse(&client.get_text(&asset.url)?, &asset.url)?;
    timings.lookup = t0.elapsed();

    // 2. The license here (COM objects stay on this thread) while another thread fetches the
    //    init segment and the first segment in one range.
    let fetcher = client.clone();
    let (file, first_end) = (pl.file.clone(), pl.end_of(0) - 1);
    let head = std::thread::spawn(move || fetcher.get_range(&file, 0, first_end));
    let license = drm.license(client, adam_id, &pl.key_id, &pl.key_uri)?;
    timings.license = t0.elapsed();
    let head = head.join().map_err(|_| anyhow!("first-bytes thread panicked"))??;
    timings.first_bytes = t0.elapsed();

    // 3. Parse, build the protected source with the audio track, queue the first samples.
    let mut reader = SampleReader::new();
    let first = reader.push(&head);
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
    let queue = |feed: &protected_source::Feed, outs: Vec<Output>| {
        let mut n = 0;
        for o in outs {
            if let Output::Sample(id, s) = o {
                if id == track.id {
                    feed.push(0, s);
                    n += 1;
                }
            }
        }
        n
    };
    queue(&feed, first);

    // 4. The protected engine on that source.
    let (etx, erx) = mpsc::channel();
    let extension = protected_source::extension(source);
    let engine = playready::protected_engine(&drm.cdm, etx, Some(&extension), None).context("protected media engine")?;
    // SAFETY: plain calls on the engine we just created.
    unsafe {
        engine.SetVolume(opts.volume)?;
        engine.SetSource(&BSTR::from(protected_source::URL))?;
        engine.Play()?;
    }
    timings.engine_ready = t0.elapsed();

    // 5. The rest of the file behind playback.
    let streamer = {
        let (client, feed, pl) = (client.clone(), feed.clone(), pl.clone());
        let track_id = track.id;
        std::thread::spawn(move || -> Result<()> {
            let mut i = 1;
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

    // 6. Run until the end, an error, or the limit.
    let meter = crate::meter::Meter::open().ok();
    let mut peak_max = 0f32;
    let mut last_report = Instant::now();
    let started = Instant::now();
    loop {
        match erx.recv_timeout(Duration::from_millis(100)) {
            Ok((e, _, _)) => {
                let e = MF_MEDIA_ENGINE_EVENT(e as i32);
                if e == MF_MEDIA_ENGINE_EVENT_PLAYING && timings.first_audio.is_none() {
                    timings.first_audio = Some(t0.elapsed());
                    eprintln!("  playing after {} ms", t0.elapsed().as_millis());
                } else if e == MF_MEDIA_ENGINE_EVENT_ERROR {
                    // SAFETY: reading the engine's error object.
                    let err = unsafe { engine.GetError() }.ok().map(|m| unsafe { (m.GetErrorCode(), m.GetExtendedErrorCode()) });
                    // SAFETY: tearing down our engine.
                    let _ = unsafe { engine.Shutdown() };
                    bail!("media engine error {err:?}");
                } else if e == MF_MEDIA_ENGINE_EVENT_ENDED {
                    break;
                } else if e == MF_MEDIA_ENGINE_EVENT_WAITING || e == MF_MEDIA_ENGINE_EVENT_STALLED {
                    eprintln!("  waiting for data ({})", if e == MF_MEDIA_ENGINE_EVENT_WAITING { "waiting" } else { "stalled" });
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(e) => bail!("engine events closed: {e}"),
        }
        if let Some(m) = &meter {
            peak_max = peak_max.max(m.peak());
        }
        if last_report.elapsed() >= Duration::from_secs(5) {
            // SAFETY: reading the playback clock.
            let (t, d) = unsafe { (engine.GetCurrentTime(), engine.GetDuration()) };
            eprintln!("  {t:6.1} / {d:6.1} s   speaker peak (last 5 s) {peak_max:.3}");
            peak_max = 0.0;
            last_report = Instant::now();
        }
        if opts.limit.is_some_and(|l| started.elapsed() >= l) {
            break;
        }
    }
    // SAFETY: tearing down our engine; the license lives until here.
    unsafe {
        let _ = engine.Pause();
        let _ = engine.Shutdown();
    }
    drop(license);
    if streamer.is_finished() {
        streamer.join().map_err(|_| anyhow!("streamer panicked"))??;
    }
    Ok(timings)
}
