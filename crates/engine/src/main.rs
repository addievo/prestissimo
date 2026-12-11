//! am-engine: plays Apple Music natively through Windows' PlayReady (no browser engine).
//!
//! Usage: am-engine play <catalogue song id | search terms> [--volume 0.25] [--seconds 20]

use am_apple as apple;
mod drm;
mod hls;
mod meter;
mod player;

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

    let timings = player::play(&client, &drm, &id, &player::Options { volume, limit })?;
    eprintln!(
        "track start: lookup {} ms, license {} ms, first bytes {} ms, engine {} ms, first audio {}",
        timings.lookup.as_millis(),
        timings.license.as_millis(),
        timings.first_bytes.as_millis(),
        timings.engine_ready.as_millis(),
        timings.first_audio.map(|d| format!("{} ms", d.as_millis())).unwrap_or_else(|| "never".into())
    );
    Ok(())
}
