//! am-engine: plays Apple Music natively through Windows' PlayReady (no browser engine).
//!
//! Usage:
//!   am-engine serve                      (driven by the am TUI over stdin/stdout)
//!   am-engine play <song id | search terms> [--volume 0.25] [--seconds 20]
//!   am-engine devices

use am_apple as apple;
mod drm;
mod hls;
mod meter;
mod outbox;
mod player;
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
        let ks = args.get(1).cloned().unwrap_or_else(|| am_media::win::playready::RECOMMENDATION.into());
        am_media::win::ensure_com();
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
        let f = am_media::win::playready::factory(&ks);
        println!("{ks:<46} factory {} in {} ms; AAC supported: {}", if f.is_ok() { "ok" } else { "FAILED" },
            t.elapsed().as_millis(), am_media::win::playready::type_supported(&ks, "audio/mp4; codecs=\"mp4a.40.2\""));
        if let Err(e) = &f {
            println!("  error: {e}");
            return Ok(());
        }
        idle("after factory");
        idle("after factory (2)");
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("search") {
        // `am-engine search <terms>`: the first catalogue song, as "<id>\t<artist - title>".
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
        bail!("usage: am-engine play <song id | search terms> [--volume 0.25] [--seconds 20]");
    }
    let query = args[1..].join(" ");
    if meter::Meter::open().is_err() {
        bail!(
            "no audio output is active on this PC (no speakers or headphones connected, monitors asleep): \
             connect headphones or wake a monitor with speakers, then try again"
        );
    }

    let t = Instant::now();
    am_media::win::ensure_com();
    let client = apple::Client::new()?;
    let after_client = t.elapsed();
    let drm = drm::Drm::open()?;
    let after_drm = t.elapsed();
    let (id, label) = if query.chars().all(|c| c.is_ascii_digit()) {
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
