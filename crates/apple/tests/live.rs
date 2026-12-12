//! Live checks against the real Apple Music API. Ignored by default; they need a user token.
//! From PowerShell (quote the `--`, or PowerShell drops it before it reaches build.ps1):
//!
//! ```text
//! $env:PRESTISSIMO_USER_TOKEN = ...; .\build.ps1 test --release -p prestissimo-apple --test live '--' --ignored --nocapture --test-threads=1 --skip live_wire_shapes
//! ```
//!
//! Output is counts and field presence only: no names, ids or tokens are printed. Requests:
//! about one per 100 library songs and albums, plus a handful (about 30 for a 1,200-song
//! library). `live_wire_shapes` (about 22 more) inspects the raw responses behind the mapping
//! decisions; run it on its own by name.
//!
//! Each call has a generous wall-clock budget, so a lost-concurrency regression (pages read one
//! at a time, about 4x slower) or a needless retry fails instead of passing quietly.

use prestissimo_apple::{artwork_url, Client, Playlist, Song};
use std::time::{Duration, Instant};

/// Budget for reading `items` library resources 100 per page with 4 pages in flight: 3 s, plus
/// 2.5 s per round of 4 pages.
fn collection_budget(items: usize) -> Duration {
    let pages = items.div_ceil(100).max(1);
    Duration::from_secs(3) + Duration::from_millis(2_500) * pages.div_ceil(4) as u32
}

/// Fails when `elapsed` is over `budget`.
fn within(what: &str, elapsed: Duration, budget: Duration) {
    println!("{what}: {elapsed:?} (budget {budget:?})");
    assert!(elapsed < budget, "{what} took {elapsed:?}, over its {budget:?} budget");
}

fn pct(n: usize, of: usize) -> String {
    format!("{n}/{of}")
}

fn song_presence(label: &str, songs: &[Song]) {
    let n = songs.len();
    let count = |f: &dyn Fn(&Song) -> bool| pct(songs.iter().filter(|s| f(s)).count(), n);
    println!(
        "{label}: {n} songs; catalog_id {}, library_id {}, name {}, artist {}, album {}, album_artist {}, \
         duration>0 {}, track_number {}, disc_number {}, year {}, genre {}, artwork {}, artwork template {}, explicit {}, date_added {}",
        count(&|s| s.catalog_id.is_some()),
        count(&|s| s.library_id.is_some()),
        count(&|s| !s.name.is_empty()),
        count(&|s| !s.artist.is_empty()),
        count(&|s| !s.album.is_empty()),
        count(&|s| s.album_artist.is_some()),
        count(&|s| s.duration_ms > 0),
        count(&|s| s.track_number.is_some()),
        count(&|s| s.disc_number.is_some()),
        count(&|s| s.year.is_some()),
        count(&|s| s.genre.is_some()),
        count(&|s| s.artwork.is_some()),
        count(&|s| s.artwork.as_deref().is_some_and(|a| a.contains("{w}"))),
        count(&|s| s.explicit),
        count(&|s| s.date_added.is_some()),
    );
}

#[test]
#[ignore = "hits the live Apple Music API; needs PRESTISSIMO_USER_TOKEN"]
fn live_library() {
    let c = Client::new().expect("client");

    let t = Instant::now();
    let mut calls = Vec::new();
    let songs = c.library_songs(&mut |f, total| calls.push((f, total))).expect("library_songs");
    let elapsed = t.elapsed();
    println!("library_songs: progress calls {}, first {:?}, last {:?}", calls.len(), calls.first(), calls.last());
    let (read, total) = *calls.last().expect("progress was reported");
    within("library_songs", elapsed, collection_budget(read));
    song_presence("library", &songs);
    let mut ids: Vec<&str> = songs.iter().filter_map(|s| s.library_id.as_deref()).collect();
    ids.sort_unstable();
    ids.dedup();
    println!("library: distinct library ids {}", ids.len());
    assert_eq!(total, Some(read), "progress ends at its total");
    assert!(read >= songs.len(), "progress counts every item read, music videos included");
    assert!(calls.windows(2).all(|w| w[0].0 <= w[1].0), "progress never goes back");
    assert!(!songs.is_empty());

    let t = Instant::now();
    let albums = c.library_albums().expect("library_albums");
    within("library_albums", t.elapsed(), collection_budget(albums.len()));
    let n = albums.len();
    let count = |f: &dyn Fn(&prestissimo_apple::Album) -> bool| pct(albums.iter().filter(|a| f(a)).count(), n);
    println!(
        "library_albums: {n} albums; catalog_id {}, library_id {}, name {}, artist {}, year {}, track_count {}, artwork {}, date_added {}",
        count(&|a| a.catalog_id.is_some()),
        count(&|a| a.library_id.is_some()),
        count(&|a| !a.name.is_empty()),
        count(&|a| !a.artist.is_empty()),
        count(&|a| a.year.is_some()),
        count(&|a| a.track_count.is_some()),
        count(&|a| a.artwork.is_some()),
        count(&|a| a.date_added.is_some()),
    );

    let t = Instant::now();
    let pls = c.library_playlists().expect("library_playlists");
    within("library_playlists", t.elapsed(), collection_budget(pls.len()));
    let n = pls.len();
    let count = |f: &dyn Fn(&Playlist) -> bool| pct(pls.iter().filter(|p| f(p)).count(), n);
    println!(
        "library_playlists: {n} playlists; library_id {}, catalog_id {}, description {}, curator {}, artwork {}, track_count {}, last_modified {}, can_edit {}",
        count(&|p| p.library_id.is_some()),
        count(&|p| p.catalog_id.is_some()),
        count(&|p| p.description.is_some()),
        count(&|p| p.curator.is_some()),
        count(&|p| p.artwork.is_some()),
        count(&|p| p.track_count.is_some()),
        count(&|p| p.last_modified.is_some()),
        count(&|p| p.can_edit),
    );

    if let Some(p) = pls.iter().find(|p| p.can_edit).or(pls.first()) {
        let t = Instant::now();
        let tracks = c.playlist_tracks(p).expect("playlist_tracks (library)");
        // Playlist tracks are read one page at a time (no total to plan on).
        within("playlist_tracks (library playlist)", t.elapsed(), Duration::from_millis(3_000) * tracks.len().div_ceil(100).max(1) as u32);
        song_presence("library playlist tracks", &tracks);
    }
}

#[test]
#[ignore = "hits the live Apple Music API; needs PRESTISSIMO_USER_TOKEN"]
fn live_catalog() {
    let c = Client::new().expect("client");

    let t = Instant::now();
    let r = c.search("daft punk", 5).expect("search");
    within("search", t.elapsed(), Duration::from_secs(3));
    println!(
        "search: songs {}, albums {}, artists {}, playlists {}",
        r.songs.len(),
        r.albums.len(),
        r.artists.len(),
        r.playlists.len()
    );
    song_presence("search songs", &r.songs);
    println!(
        "search: albums with catalog_id {}, year {}, track_count {}, artwork {}; artists with catalog_id {}, artwork {}; playlists with catalog_id {}, curator {}, description {}",
        pct(r.albums.iter().filter(|a| a.catalog_id.is_some()).count(), r.albums.len()),
        pct(r.albums.iter().filter(|a| a.year.is_some()).count(), r.albums.len()),
        pct(r.albums.iter().filter(|a| a.track_count.is_some()).count(), r.albums.len()),
        pct(r.albums.iter().filter(|a| a.artwork.is_some()).count(), r.albums.len()),
        pct(r.artists.iter().filter(|a| a.catalog_id.is_some()).count(), r.artists.len()),
        pct(r.artists.iter().filter(|a| a.artwork.is_some()).count(), r.artists.len()),
        pct(r.playlists.iter().filter(|p| p.catalog_id.is_some()).count(), r.playlists.len()),
        pct(r.playlists.iter().filter(|p| p.curator.is_some()).count(), r.playlists.len()),
        pct(r.playlists.iter().filter(|p| p.description.is_some()).count(), r.playlists.len()),
    );
    if let Some(a) = r.artists.iter().find_map(|a| a.artwork.as_deref()) {
        let url = artwork_url(a, 100);
        println!("artist artwork_url filled: no placeholders left {}", !url.contains('{'));
    }
    assert!(!r.songs.is_empty());

    if let Some(p) = r.playlists.first() {
        let t = Instant::now();
        let tracks = c.playlist_tracks(p).expect("playlist_tracks (catalogue)");
        within("playlist_tracks (catalogue playlist)", t.elapsed(), Duration::from_millis(3_000) * tracks.len().div_ceil(100).max(1) as u32);
        song_presence("catalogue playlist tracks", &tracks);
    }

    let id = r.songs[0].catalog_id.clone().expect("catalog id");
    let t = Instant::now();
    let lines = c.lyrics(&id).expect("lyrics");
    within("lyrics", t.elapsed(), Duration::from_secs(3));
    println!(
        "lyrics: {} lines, timed {}, with end {}, empty text {}",
        lines.len(),
        lines.iter().filter(|l| l.start_ms.is_some()).count(),
        lines.iter().filter(|l| l.end_ms.is_some()).count(),
        lines.iter().filter(|l| l.text.is_empty()).count(),
    );
    assert!(lines.windows(2).all(|w| w[0].start_ms <= w[1].start_ms), "lines in time order");
}

#[test]
#[ignore = "hits the live Apple Music API; needs PRESTISSIMO_USER_TOKEN"]
fn live_recent() {
    let c = Client::new().expect("client");
    let t = Instant::now();
    let recent = c.recent_tracks(10).expect("recent_tracks");
    within("recent_tracks", t.elapsed(), Duration::from_secs(3));
    song_presence("recent", &recent);
    assert!(recent.len() <= 10);
}

/// The `offset` of a `next` link.
fn next_offset(v: &serde_json::Value) -> Option<usize> {
    let next = v.get("next")?.as_str()?;
    next.split_once('?')?.1.split('&').find_map(|kv| kv.strip_prefix("offset="))?.parse().ok()
}

/// The HTTP status in an `api_get` error, without the response body.
fn status_of(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    s.find("HTTP ").map(|i| s[i + 5..].chars().take(3).collect()).unwrap_or_else(|| "transport error".into())
}

/// The `itunes:timing` value of a TTML document, if any.
fn timing_of(ttml: &str) -> &str {
    ttml.find("itunes:timing=\"").map(|i| &ttml[i + 15..]).and_then(|r| r.split('"').next()).unwrap_or("(none)")
}

/// Raw wire facts behind the mapping decisions (catalogue ids, playParams, syncedLyrics), as
/// counts only. About 22 requests.
#[test]
#[ignore = "hits the live Apple Music API; needs PRESTISSIMO_USER_TOKEN"]
fn live_wire_shapes() {
    use serde_json::Value;
    let c = Client::new().expect("client");
    let sf = c.storefront.clone();
    let present = |v: &Value, k: &str| v.get(k).is_some_and(|x| !x.is_null() && x != "");

    let sfv = c.api_get("/v1/me/storefront", &[]).expect("storefront");
    let lang = sfv["data"][0]["attributes"]["defaultLanguageTag"].as_str().unwrap_or("en-US").to_string();
    println!("storefront: defaultLanguageTag present {}", sfv["data"][0]["attributes"]["defaultLanguageTag"].is_string());

    // Library songs: which catalogue ids does playParams carry?
    let (mut n, mut pp, mut cat, mut rep, mut both, mut equal, mut rep_only, mut neither, mut pages) = (0, 0, 0, 0, 0, 0, 0, 0, 0);
    let mut rep_only_ids: Vec<String> = Vec::new();
    let mut offset = 0usize;
    loop {
        let off = offset.to_string();
        let v = c.api_get("/v1/me/library/songs", &[("limit", "100"), ("offset", &off)]).expect("library page");
        pages += 1;
        for s in v["data"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            n += 1;
            let p = &s["attributes"]["playParams"];
            if p.is_object() {
                pp += 1;
            }
            let (has_cat, has_rep) = (present(p, "catalogId"), present(p, "reportingId"));
            cat += has_cat as usize;
            rep += has_rep as usize;
            if has_cat && has_rep {
                both += 1;
                equal += (p["catalogId"] == p["reportingId"]) as usize;
            }
            if has_rep && !has_cat {
                rep_only += 1;
                if rep_only_ids.len() < 25 {
                    if let Some(id) = p["reportingId"].as_str().map(str::to_string).or_else(|| p["reportingId"].as_u64().map(|x| x.to_string())) {
                        rep_only_ids.push(id);
                    }
                }
            }
            neither += (!has_cat && !has_rep) as usize;
        }
        match next_offset(&v) {
            Some(o) if o > offset && pages < 40 => offset = o,
            _ => break,
        }
    }
    println!(
        "library songs raw: {n} in {pages} pages; playParams {pp}, catalogId {cat}, reportingId {rep}, both {both} (equal {equal}), reportingId only {rep_only}, neither {neither}"
    );

    if !rep_only_ids.is_empty() {
        let ids = rep_only_ids.join(",");
        match c.api_get(&format!("/v1/catalog/{sf}/songs"), &[("ids", &ids)]) {
            Ok(v) => {
                let data = v["data"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                let same = data.iter().filter(|d| d["id"].as_str().is_some_and(|id| rep_only_ids.iter().any(|r| r == id))).count();
                let playable = data.iter().filter(|d| d["attributes"]["playParams"].is_object()).count();
                println!(
                    "catalogue lookup of {} reportingId-only ids: {} found, {} with the same id, {} with playParams",
                    rep_only_ids.len(),
                    data.len(),
                    same,
                    playable
                );
            }
            Err(e) => println!("catalogue lookup of reportingId-only ids: HTTP {}", status_of(&e)),
        }
    }

    // Catalogue songs: is playParams always present on playable search, playlist and recent songs?
    let v = c
        .api_get(&format!("/v1/catalog/{sf}/search"), &[("term", "love"), ("types", "songs,playlists"), ("limit", "25")])
        .expect("search");
    let songs = v["results"]["songs"]["data"].as_array().cloned().unwrap_or_default();
    let synced = songs.iter().filter(|s| s["attributes"]["hasTimeSyncedLyrics"] == true).count();
    println!(
        "search raw: {} songs, playParams {}, hasLyrics {}, hasTimeSyncedLyrics {}",
        songs.len(),
        songs.iter().filter(|s| s["attributes"]["playParams"].is_object()).count(),
        songs.iter().filter(|s| s["attributes"]["hasLyrics"] == true).count(),
        synced
    );
    if let Some(pl) = v["results"]["playlists"]["data"][0]["id"].as_str() {
        match c.api_get(&format!("/v1/catalog/{sf}/playlists/{pl}/tracks"), &[("limit", "100")]) {
            Ok(t) => {
                let d = t["data"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                println!(
                    "catalogue playlist tracks raw: {} items, songs {}, music videos {}, playParams {}, meta.total {}, next {}",
                    d.len(),
                    d.iter().filter(|x| x["type"] == "songs").count(),
                    d.iter().filter(|x| x["type"] == "music-videos").count(),
                    d.iter().filter(|x| x["attributes"]["playParams"].is_object()).count(),
                    t["meta"]["total"].is_number(),
                    t["next"].is_string()
                );
            }
            Err(e) => println!("catalogue playlist tracks: HTTP {}", status_of(&e)),
        }
    }
    match c.api_get("/v1/me/recent/played/tracks", &[("limit", "30")]) {
        Ok(r) => {
            let d = r["data"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let of = |t: &str| d.iter().filter(|x| x["type"] == t).count();
            let pp_of = |t: &str| d.iter().filter(|x| x["type"] == t && x["attributes"]["playParams"].is_object()).count();
            println!(
                "recent raw: {} items; songs {} (playParams {}), library-songs {} (playParams {}), other {}",
                d.len(),
                of("songs"),
                pp_of("songs"),
                of("library-songs"),
                pp_of("library-songs"),
                d.len() - of("songs") - of("library-songs")
            );
        }
        Err(e) => println!("recent: HTTP {}", status_of(&e)),
    }

    // Lyrics endpoints for a song that has time-synced lyrics.
    let song = songs.iter().find(|s| s["attributes"]["hasTimeSyncedLyrics"] == true).or(songs.first());
    if let Some(id) = song.and_then(|s| s["id"].as_str()) {
        let base = format!("/v1/catalog/{sf}/songs/{id}");
        let show = |label: &str, r: anyhow::Result<Value>| match r {
            Ok(v) => {
                let a = &v["data"][0]["attributes"];
                let ttml = a["ttml"].as_str().or(a["ttmlLocalizations"].as_str()).unwrap_or("");
                println!("{label}: 200, ttml {} bytes, timing {}", ttml.len(), timing_of(ttml));
            }
            Err(e) => println!("{label}: HTTP {}", status_of(&e)),
        };
        show("lyrics", c.api_get(&format!("{base}/lyrics"), &[]));
        show("syncedLyrics (no params)", c.api_get(&format!("{base}/syncedLyrics"), &[]));
        show(
            "syncedLyrics (l, extend=ttmlLocalizations)",
            c.api_get(&format!("{base}/syncedLyrics"), &[("l", &lang), ("extend", "ttmlLocalizations")]),
        );
    }
}
