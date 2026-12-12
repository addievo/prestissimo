//! Syncs the real library into the default location and times searches on it.
//! Needs the Apple Music user token (PRESTISSIMO_USER_TOKEN or %APPDATA%\prestissimo\user-token.txt).
//! Prints counts and timings only.

use std::time::Instant;

fn main() -> anyhow::Result<()> {
    let t = Instant::now();
    let client = prestissimo_apple::Client::new()?;
    println!("client: {} ms", t.elapsed().as_millis());
    let path = prestissimo_library::default_path();
    let mut lib = prestissimo_library::open(&path)?;
    let stats = lib.sync(&client, &mut |p| {
        if p.done == 0 || p.total == Some(p.done) {
            println!("  {} {}{}", p.stage, p.done, p.total.map(|t| format!(" of {t}")).unwrap_or_default());
        }
    })?;
    println!(
        "synced {} songs, {} albums, {} playlists in {} ms -> {}",
        stats.songs, stats.albums, stats.playlists, stats.millis, path.display()
    );
    drop(lib);

    let t = Instant::now();
    let lib = prestissimo_library::open(&path)?;
    println!("open: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    let playable = lib.songs(prestissimo_library::SongSort::Name, 0, usize::MAX)?.iter().filter(|s| s.catalog_id.is_some()).count();
    println!("playable from the catalogue: {playable} of {}", lib.song_count()?);
    let mut times = Vec::new();
    for q in ["a", "th", "lo", "the", "love", "s", "m", "ra", "beat", "you me", "i", "o"] {
        let t = Instant::now();
        let n = lib.search(q, 500)?.len();
        times.push((t.elapsed().as_secs_f64() * 1000.0, q, n));
    }
    times.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    println!("search over the real library, slowest first (ms, query, hits):");
    for (ms, q, n) in times.iter().take(4) {
        println!("  {ms:.3}  {q:?}  {n}");
    }
    Ok(())
}
