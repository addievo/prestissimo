//! prestissimo-engine: plays Apple Music natively through Windows' PlayReady (no browser engine).
//!
//! Usage:
//!   prestissimo-engine serve                      (driven by the Prestissimo TUI over stdin/stdout)
//!   prestissimo-engine play <song id | ra. station or episode id | search terms> [--volume 0.25] [--seconds 20]
//!   prestissimo-engine devices

use prestissimo_apple as apple;
mod drm;
mod fatal;
mod hls;
mod meter;
mod outbox;
mod player;
mod radio;
mod serve;

use anyhow::{bail, Result};
use std::time::{Duration, Instant};

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |args: &mut Vec<String>, name: &str| -> Option<String> {
        let i = args.iter().position(|a| a == name)?;
        args.remove(i);
        (i < args.len()).then(|| args.remove(i))
    };
    let volume = flag(&mut args, "--volume").and_then(|v| v.parse().ok()).unwrap_or(0.25f64).clamp(0.0, 1.0);
    let limit = flag(&mut args, "--seconds").and_then(|v| v.parse::<u64>().ok()).map(Duration::from_secs);
    if args.first().map(String::as_str) == Some("serve") {
        return serve::serve();
    }
    if args.first().map(String::as_str) == Some("diag-keysystem") {
        // Diagnostic: CPU this process burns while idle after creating the PlayReady factory
        // for one key system (Windows allows one key system per process).
        let ks = args.get(1).cloned().unwrap_or_else(|| prestissimo_media::win::playready::RECOMMENDATION.into());
        prestissimo_media::win::ensure_com();
        let cpu = || {
            use windows::Win32::Foundation::FILETIME;
            use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
            let ms = |f: FILETIME| ((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)) / 10_000;
            let (mut c, mut e, mut k, mut u) = Default::default();
            // SAFETY: our own process pseudo-handle and out structs.
            unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }.ok();
            (ms(u), ms(k))
        };
        let idle = |label: &str| {
            let (u0, k0) = cpu();
            std::thread::sleep(Duration::from_secs(3));
            let (u1, k1) = cpu();
            println!("{ks:<46} {label:<22} user {:>4} ms  kernel {:>4} ms (per 3 s)", u1 - u0, k1 - k0);
        };
        idle("before factory");
        let t = Instant::now();
        let f = prestissimo_media::win::playready::factory(&ks);
        println!("{ks:<46} factory {} in {} ms; AAC supported: {}", if f.is_ok() { "ok" } else { "FAILED" },
            t.elapsed().as_millis(), prestissimo_media::win::playready::type_supported(&ks, "audio/mp4; codecs=\"mp4a.40.2\""));
        if let Err(e) = &f {
            println!("  error: {e}");
            return Ok(());
        }
        idle("after factory");
        idle("after factory (2)");
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("diag-nolicense-warm") {
        // Experiment: does a protected pipeline WITHOUT a license warm Windows' protected path?
        // `diag-nolicense-warm <id> warm|control` in a fresh process each.
        let id = args.get(1).cloned().unwrap_or_else(|| "1708274783".into());
        let warm_first = args.get(2).map(String::as_str) == Some("warm");
        let t = Instant::now();
        prestissimo_media::win::ensure_com();
        let client = apple::Client::new()?;
        let drm = drm::Drm::open()?;
        eprintln!("[{:>6} ms] client and DRM module ready", t.elapsed().as_millis());
        if warm_first {
            // Encrypted bytes only: stream lookup and the first segment, no license request.
            let assets = client.web_playback(&id)?;
            let asset = assets.iter().find(|a| a.flavor.ends_with("ctrp256")).ok_or_else(|| anyhow::anyhow!("no ctrp256"))?;
            let pl = hls::parse(&client.get_text(&asset.url)?, &asset.url)?;
            let mut all = client.get_range(&pl.file, pl.init.offset, pl.end_of(0) - 1)?;
            let first = all.split_off(pl.init.len as usize);
            let (tx, _rx) = std::sync::mpsc::channel();
            let session = prestissimo_media::win::playready::session(&drm.cdm, tx)?; // no request, no license
            let p = player::Prepared {
                catalog_id: id.clone(), playlist: pl, license: drm::License { session }, init: all, start_segment: 0, first,
                prepared_at: Instant::now(), lookup_ms: 0, license_ms: 0, bytes_ms: 0, live: None, rebase: false,
            };
            let w0 = Instant::now();
            let mut w = player::Track::start(Some(&client), &drm, p, 0.0, 0.0, true, None)?;
            let mut seen = Vec::new();
            while w0.elapsed() < Duration::from_secs(12) {
                for e in w.poll() {
                    seen.push(format!("{e:?} at {} ms", w0.elapsed().as_millis()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!("[{:>6} ms] no-license pipeline events over 12 s: {seen:?}", t.elapsed().as_millis());
            player::retire(w);
        }
        let p0 = Instant::now();
        let p = player::prepare(&client, &drm, &id, 0.0)?;
        let prep_ms = p0.elapsed().as_millis();
        let s0 = Instant::now();
        let mut track = player::Track::start(Some(&client), &drm, p, 0.0, 0.0, true, None)?;
        loop {
            if track.poll().iter().any(|e| matches!(e, player::TrackEvent::Playing { .. })) {
                break;
            }
            if s0.elapsed() > Duration::from_secs(30) {
                anyhow::bail!("licensed play never started");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        println!(
            "{}: licensed play: prepare {prep_ms} ms, pipeline to first audio {} ms (process age {} ms)",
            if warm_first { "after no-license warm" } else { "control (cold)" },
            s0.elapsed().as_millis(),
            t.elapsed().as_millis()
        );
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("search") {
        // `prestissimo-engine search <terms>`: the first catalogue song, as "<id>\t<artist - title>".
        let client = apple::Client::new()?;
        let (id, label) = client.search_song(&args[1..].join(" "))?;
        println!("{id}\t{label}");
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("devices") {
        for (name, desc, default) in meter::render_devices()? {
            println!("{} {name}  [{desc}]", if default { "*" } else { " " });
        }
        return Ok(());
    }
    if args.first().map(String::as_str) != Some("play") || args.len() < 2 {
        bail!("usage: prestissimo-engine play <song id | search terms> [--volume 0.25] [--seconds 20]");
    }
    let query = args[1..].join(" ");
    if meter::Meter::open().is_err() {
        bail!(
            "no audio output is active on this PC (no speakers or headphones connected, monitors asleep): \
             connect headphones or wake a monitor with speakers, then try again"
        );
    }

    let t = Instant::now();
    prestissimo_media::win::ensure_com();
    let client = apple::Client::new()?;
    let after_client = t.elapsed();
    let drm = std::sync::Arc::new(drm::Drm::open()?);
    let after_drm = t.elapsed();
    let (id, label) = if apple::radio::is_radio_id(&query) {
        // A live station or a radio episode: played through the radio path.
        (query.clone(), "radio".to_string())
    } else if query.chars().all(|c| c.is_ascii_digit()) {
        let l = client.song_label(&query)?;
        (query, l)
    } else {
        client.search_song(&query)?
    };
    eprintln!(
        "startup: client {} ms, PlayReady module {} ms, track resolved {} ms  [{label} ({id}), storefront {}]",
        after_client.as_millis(),
        (after_drm - after_client).as_millis(),
        t.elapsed().as_millis(),
        client.storefront
    );

    player::play_once(&client, &drm, &id, volume, limit)?;
    Ok(())
}
