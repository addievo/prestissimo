//! What each MCP tool does, over three seams ([`Player`], [`Library`], [`Catalogue`]) so all of
//! it runs under tests with fakes. Every tool answers with plain text for the AI client; a
//! failure is an `Err` with a short message, which the server reports as a tool error.
//!
//! Player commands go to the running player over its control pipe. Searches are done here: the
//! library is read directly and the catalogue is asked directly, so the player never waits on
//! either. There is deliberately no lyrics tool.

use crate::player::Player;
use crate::sources::{Catalogue, Library};
use prestissimo_apple::{Playlist, Song};
use prestissimo_protocol::control::{ControlRequest, ControlResponse, NowPlaying, SongInfo};
use schemars::JsonSchema;
use serde::Deserialize;
use std::fmt::Write as _;

/// Results a search lists unless asked for another number.
pub const SEARCH_DEFAULT: usize = 10;
pub const LIBRARY_SEARCH_MAX: usize = 100;
/// Apple's catalogue search returns at most 25 per type.
pub const CATALOG_SEARCH_MAX: usize = 25;
pub const QUEUE_DEFAULT: usize = 20;
pub const QUEUE_MAX: usize = 500;
pub const RECENT_DEFAULT: usize = 10;
pub const RECENT_MAX: usize = 50;
/// How many matches `play` queues, the best one first.
pub const PLAY_MATCHES: usize = 50;
/// The longest search query taken.
pub const MAX_QUERY: usize = 200;
/// What the player's "busy" answer says (see `prestissimo_tui::control::BUSY_MESSAGE`): the request
/// timed out but is still queued in the player and may run.
const MAY_STILL_HAPPEN: &str = "may still take effect";
/// The most playlists listed.
pub const MAX_PLAYLISTS: usize = 500;

// ---- tool arguments (their doc comments are the schema descriptions the AI client sees) ----

/// A song to play or queue: by search words, or by catalogue id.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SongArgs {
    /// Words to find the song by: title, artist and album words in any order, such as
    /// "bohemian rhapsody queen". Your library is searched first, then the Apple Music catalogue.
    #[serde(default)]
    pub query: Option<String>,
    /// An Apple Music catalogue song id (digits, as search_library, search_catalog and
    /// recently_played list it). Used instead of query when both are given.
    #[serde(default)]
    pub catalog_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct AddArgs {
    /// Words to find the song by (title, artist, album). Library first, then the catalogue.
    #[serde(default)]
    pub query: Option<String>,
    /// An Apple Music catalogue song id, used instead of query when both are given.
    #[serde(default)]
    pub catalog_id: Option<String>,
    /// true: play it right after the current song. false or absent: add it to the end of the queue.
    #[serde(default)]
    pub next: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct PlaylistArgs {
    /// The playlist's name in your library (case does not matter; list_playlists shows them).
    pub name: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SeekArgs {
    /// The position to move to, in seconds from the start of the current song.
    #[schemars(range(min = 0))]
    pub seconds: f64,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct VolumeArgs {
    /// The volume, from 0 (silent) to 100 (full).
    #[schemars(range(min = 0, max = 100))]
    pub percent: i64,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct QueueArgs {
    /// How many songs to list, from the current one on (default 20, at most 500).
    #[serde(default)]
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct LibrarySearchArgs {
    /// Words to search for in song titles, artists and albums.
    pub query: String,
    /// How many songs to list (default 10, at most 100).
    #[serde(default)]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct CatalogSearchArgs {
    /// Words to search for in the Apple Music catalogue.
    pub query: String,
    /// How many songs to list (default 10, at most 25).
    #[serde(default)]
    #[schemars(range(min = 1, max = 25))]
    pub limit: Option<i64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RecentArgs {
    /// How many tracks to list, newest first (default 10, at most 50).
    #[serde(default)]
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<i64>,
}

// ---- argument checks ----

/// What a song argument names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Id(String),
    Query(String),
}

/// The song a `query` / `catalog_id` pair names (the id wins when both are given).
pub fn target(query: Option<String>, catalog_id: Option<String>) -> Result<Target, String> {
    let clean = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(id) = clean(catalog_id) {
        return catalog_id_arg(&id).map(Target::Id);
    }
    match clean(query) {
        Some(q) => query_arg(&q).map(Target::Query),
        None => Err("Give a query (words from the song's title, artist or album) or a catalog_id.".into()),
    }
}

/// A catalogue song id: letters and digits only (Apple's are digits), so it is safe anywhere.
pub fn catalog_id_arg(id: &str) -> Result<String, String> {
    let id = id.trim();
    if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!("\"{}\" is not an Apple Music catalogue id (those are digits, such as 1440806041).", clip(id, 40)));
    }
    Ok(id.to_string())
}

pub fn query_arg(query: &str) -> Result<String, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("The query is empty.".into());
    }
    if q.chars().count() > MAX_QUERY {
        return Err(format!("The query is longer than {MAX_QUERY} characters."));
    }
    // Control characters (a pasted line break) are word breaks.
    Ok(q.chars().map(|c| if c.is_control() { ' ' } else { c }).collect())
}

/// A `limit` argument: `default` when absent, at most `max`, and at least 1.
pub fn limit_arg(limit: Option<i64>, default: usize, max: usize) -> Result<usize, String> {
    match limit {
        None => Ok(default),
        Some(n) if n < 1 => Err(format!("limit must be at least 1 (it was {n}).")),
        Some(n) => Ok((n as u64).min(max as u64) as usize),
    }
}

pub fn percent_arg(percent: i64) -> Result<u8, String> {
    u8::try_from(percent).ok().filter(|p| *p <= 100).ok_or_else(|| format!("percent must be 0 to 100 (it was {percent})."))
}

pub fn seconds_arg(seconds: f64) -> Result<f64, String> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(format!("seconds must be a position of 0 or more (it was {seconds})."));
    }
    Ok(seconds)
}

// ---- formatting ----

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// m:ss (h:mm:ss past an hour).
pub fn clock(seconds: f64) -> String {
    let s = if seconds.is_finite() { seconds.max(0.0) as u64 } else { 0 };
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn describe(name: &str, artist: &str, album: &str) -> String {
    let mut out = if name.is_empty() { "an untitled song".to_string() } else { format!("\"{name}\"") };
    if !artist.is_empty() {
        let _ = write!(out, " by {artist}");
    }
    if !album.is_empty() {
        let _ = write!(out, ", from {album}");
    }
    out
}

pub fn describe_song(s: &Song) -> String {
    describe(&s.name, &s.artist, &s.album)
}

pub fn describe_info(s: &SongInfo) -> String {
    describe(&s.name, &s.artist, &s.album)
}

/// One numbered result line: what it is, how long, and the id to play it by.
fn song_line(out: &mut String, n: usize, s: &Song) {
    let _ = write!(out, "{n}. {}", describe_song(s));
    if s.duration_ms > 0 {
        let _ = write!(out, " ({})", clock(s.duration_ms as f64 / 1000.0));
    }
    match &s.catalog_id {
        Some(id) => {
            let _ = writeln!(out, " [catalog_id {id}]");
        }
        None => out.push_str(" [not playable: not in the Apple Music catalogue]\n"),
    }
}

pub fn describe_now(np: &NowPlaying) -> String {
    let what = describe_info(&np.song);
    let state = match np.state.as_str() {
        "playing" => "Playing",
        "paused" => "Paused",
        "loading" => "Loading",
        _ => "Stopped at",
    };
    let duration = if np.duration > 0.0 { format!(" of {}", clock(np.duration)) } else { String::new() };
    format!("{state} {what}: {}{duration}, volume {}%.", clock(np.position), np.volume_percent)
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub fn song_info(s: &Song) -> SongInfo {
    SongInfo { catalog_id: s.catalog_id.clone(), name: s.name.clone(), artist: s.artist.clone(), album: s.album.clone(), duration_ms: s.duration_ms }
}

fn playable(s: &Song) -> bool {
    s.catalog_id.as_deref().is_some_and(|id| !id.trim().is_empty())
}

/// Where a resolved song came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Library,
    Catalogue,
    Id,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Source::Library => "from your library",
            Source::Catalogue => "from the Apple Music catalogue",
            Source::Id => "by catalogue id",
        }
    }
}

/// Playable songs for a song argument, the best match first.
#[derive(Debug)]
pub struct Found {
    pub songs: Vec<Song>,
    pub source: Source,
}

pub struct Tools<P, L, C> {
    pub player: P,
    pub library: L,
    pub catalogue: C,
}

impl<P: Player, L: Library, C: Catalogue> Tools<P, L, C> {
    pub fn new(player: P, library: L, catalogue: C) -> Self {
        Tools { player, library, catalogue }
    }

    /// A request to the player; its own refusals ("nothing playing") come back as `Err`.
    fn ask(&self, request: ControlRequest) -> Result<ControlResponse, String> {
        match self.player.request(request) {
            // A player that took too long still runs the request later: trying again would do
            // it twice (skip two songs, say).
            Ok(ControlResponse::Error { message }) if message.contains(MAY_STILL_HAPPEN) => {
                Err(format!("{} Check now_playing or queue before trying again, so it is not done twice.", sentence(&message)))
            }
            Ok(ControlResponse::Error { message }) => Err(sentence(&message)),
            Ok(r) => Ok(r),
            Err(e) => Err(format!("The player could not be reached: {e:#}")),
        }
    }

    /// A command that answers Ok.
    fn command(&self, request: ControlRequest) -> Result<(), String> {
        match self.ask(request)? {
            ControlResponse::Ok => Ok(()),
            other => Err(unexpected(&other)),
        }
    }

    /// `done`, followed by what plays now (when the player can say).
    fn then_now(&self, done: &str) -> String {
        match self.ask(ControlRequest::NowPlaying) {
            Ok(ControlResponse::NowPlaying { now: Some(np) }) => format!("{done} {}", describe_now(&np)),
            _ => done.to_string(),
        }
    }

    // ---- the tools ----

    pub fn now_playing(&self) -> Result<String, String> {
        match self.ask(ControlRequest::NowPlaying)? {
            ControlResponse::NowPlaying { now: Some(np) } => Ok(describe_now(&np)),
            // No current song, but songs may be queued (add_to_queue on an idle player).
            ControlResponse::NowPlaying { now: None } => Ok(match self.ask(ControlRequest::Queue { limit: QUEUE_MAX }) {
                Ok(ControlResponse::Queue { songs, .. }) if songs.is_empty() => "Nothing is playing, and the queue is empty.".into(),
                Ok(ControlResponse::Queue { songs, .. }) => {
                    let n = if songs.len() >= QUEUE_MAX { format!("{QUEUE_MAX} or more songs") } else { plural(songs.len(), "song", "songs") };
                    let (is, them) = if songs.len() == 1 { ("is", "it") } else { ("are", "them") };
                    format!("Nothing is playing. {n} {is} queued; resume starts {them}.")
                }
                _ => "Nothing is playing.".into(),
            }),
            other => Err(unexpected(&other)),
        }
    }

    /// Finds playable songs for a song argument: the library first, then the catalogue.
    pub fn resolve(&self, target: &Target, max: usize) -> Result<Found, String> {
        let query = match target {
            Target::Id(id) => {
                let song = match self.catalogue.song(id) {
                    Ok(Some(song)) if playable(&song) => song,
                    Ok(_) => return Err(format!("There is no Apple Music song with the id {id}.")),
                    // The catalogue cannot be asked about it (offline, say): the player can still try.
                    Err(_) => Song { catalog_id: Some(id.clone()), name: format!("Song {id}"), ..Song::default() },
                };
                return Ok(Found { songs: vec![song], source: Source::Id });
            }
            Target::Query(q) => q,
        };
        let mut library_failed = None;
        match self.library.search(query, max) {
            Ok(songs) => {
                let songs: Vec<Song> = songs.into_iter().filter(playable).collect();
                if !songs.is_empty() {
                    return Ok(Found { songs, source: Source::Library });
                }
            }
            Err(e) => library_failed = Some(format!("{e:#}")),
        }
        let note = library_failed.map(|e| format!(" (the library search failed: {e})")).unwrap_or_default();
        match self.catalogue.search_songs(query, max.min(CATALOG_SEARCH_MAX)) {
            Ok(songs) => {
                let songs: Vec<Song> = songs.into_iter().filter(playable).collect();
                if songs.is_empty() {
                    Err(format!("Nothing playable matches \"{query}\" in your library or the Apple Music catalogue{note}."))
                } else {
                    Ok(Found { songs, source: Source::Catalogue })
                }
            }
            Err(e) => Err(format!("Nothing playable matches \"{query}\" in your library, and the Apple Music catalogue could not be searched: {e:#}{note}")),
        }
    }

    pub fn play(&self, args: SongArgs) -> Result<String, String> {
        let target = target(args.query, args.catalog_id)?;
        let found = self.resolve(&target, PLAY_MATCHES)?;
        let first = describe_song(&found.songs[0]);
        let rest = found.songs.len() - 1;
        self.command(ControlRequest::Play { songs: found.songs.iter().map(song_info).collect(), start: 0 })?;
        let queued = if rest > 0 { format!(", with {} queued after it", plural(rest, "more match", "more matches")) } else { String::new() };
        Ok(format!("Playing {first} ({}){queued}.", found.source.label()))
    }

    pub fn play_playlist(&self, args: PlaylistArgs) -> Result<String, String> {
        let wanted = args.name.trim();
        if wanted.is_empty() {
            return Err("Give the playlist's name.".into());
        }
        let all = self.library.playlists().map_err(|e| format!("The library could not be read: {e:#}"))?;
        let playlist = pick_playlist(&all, wanted)?;
        let songs = self.library.playlist_songs(playlist).map_err(|e| format!("The playlist could not be read: {e:#}"))?;
        let playable_count = songs.iter().filter(|s| playable(s)).count();
        if playable_count == 0 {
            return Err(format!("The playlist \"{}\" has no playable songs.", playlist.name));
        }
        self.command(ControlRequest::Play { songs: songs.iter().map(song_info).collect(), start: 0 })?;
        let skipped = songs.len() - playable_count;
        let note = if skipped > 0 { format!(" ({} not playable, skipped)", plural(skipped, "song", "songs")) } else { String::new() };
        let first = songs.iter().find(|s| playable(s)).map(describe_song).unwrap_or_default();
        // The queue is the playlist in its order; the player's shuffle setting, when on,
        // shuffles what follows the first song.
        Ok(format!("Playing the playlist \"{}\": {}{note}, starting with {first}.", playlist.name, plural(playable_count, "song", "songs")))
    }

    pub fn pause(&self) -> Result<String, String> {
        self.command(ControlRequest::Pause)?;
        Ok(self.then_now("Paused."))
    }

    pub fn resume(&self) -> Result<String, String> {
        self.command(ControlRequest::Resume)?;
        Ok(self.then_now("Resumed."))
    }

    pub fn next(&self) -> Result<String, String> {
        self.command(ControlRequest::Next)?;
        Ok(self.then_now("Skipped to the next song."))
    }

    pub fn previous(&self) -> Result<String, String> {
        self.command(ControlRequest::Previous)?;
        Ok(self.then_now("Went back."))
    }

    pub fn seek(&self, args: SeekArgs) -> Result<String, String> {
        let seconds = seconds_arg(args.seconds)?;
        self.command(ControlRequest::Seek { seconds })?;
        Ok(self.then_now(&format!("Moved to {}.", clock(seconds))))
    }

    pub fn set_volume(&self, args: VolumeArgs) -> Result<String, String> {
        let percent = percent_arg(args.percent)?;
        self.command(ControlRequest::SetVolume { percent })?;
        Ok(format!("Volume set to {percent}%."))
    }

    pub fn queue(&self, args: QueueArgs) -> Result<String, String> {
        let limit = limit_arg(args.limit, QUEUE_DEFAULT, QUEUE_MAX)?;
        match self.ask(ControlRequest::Queue { limit })? {
            ControlResponse::Queue { songs, .. } if songs.is_empty() => Ok("The queue is empty.".into()),
            ControlResponse::Queue { current, songs } => {
                let mut out = match current {
                    Some(_) => format!("The queue from the current song on ({}):\n", plural(songs.len(), "song", "songs")),
                    None => format!("The queue ({}; nothing has started yet):\n", plural(songs.len(), "song", "songs")),
                };
                for (i, s) in songs.iter().enumerate() {
                    let _ = write!(out, "{}. {}", i + 1, describe_info(s));
                    if s.duration_ms > 0 {
                        let _ = write!(out, " ({})", clock(s.duration_ms as f64 / 1000.0));
                    }
                    out.push_str(if current == Some(i) { " [current]\n" } else { "\n" });
                }
                Ok(out.trim_end().to_string())
            }
            other => Err(unexpected(&other)),
        }
    }

    pub fn add_to_queue(&self, args: AddArgs) -> Result<String, String> {
        let target = target(args.query, args.catalog_id)?;
        let next = args.next.unwrap_or(false);
        let found = self.resolve(&target, 1)?;
        let song = &found.songs[0];
        self.command(ControlRequest::Enqueue { songs: vec![song_info(song)], next })?;
        let place = if next { "to play next" } else { "at the end of the queue" };
        Ok(format!("Added {} ({}) {place}.", describe_song(song), found.source.label()))
    }

    pub fn search_library(&self, args: LibrarySearchArgs) -> Result<String, String> {
        let query = query_arg(&args.query)?;
        let limit = limit_arg(args.limit, SEARCH_DEFAULT, LIBRARY_SEARCH_MAX)?;
        let songs = self.library.search(&query, limit).map_err(|e| format!("The library search failed: {e:#}"))?;
        Ok(song_list(&format!("Your library, \"{query}\""), &songs))
    }

    pub fn search_catalog(&self, args: CatalogSearchArgs) -> Result<String, String> {
        let query = query_arg(&args.query)?;
        let limit = limit_arg(args.limit, SEARCH_DEFAULT, CATALOG_SEARCH_MAX)?;
        let songs = self.catalogue.search_songs(&query, limit).map_err(|e| format!("The Apple Music catalogue search failed: {e:#}"))?;
        Ok(song_list(&format!("The Apple Music catalogue, \"{query}\""), &songs))
    }

    pub fn list_playlists(&self) -> Result<String, String> {
        let all = self.library.playlists().map_err(|e| format!("The library could not be read: {e:#}"))?;
        if all.is_empty() {
            return Ok("Your library has no playlists (or has not been synced yet: open Prestissimo once).".into());
        }
        let mut out = format!("Your playlists ({}):\n", all.len());
        for p in all.iter().take(MAX_PLAYLISTS) {
            let _ = write!(out, "- {}", p.name);
            if let Some(n) = p.track_count {
                let _ = write!(out, " ({})", plural(n as usize, "song", "songs"));
            }
            out.push('\n');
        }
        if all.len() > MAX_PLAYLISTS {
            let _ = writeln!(out, "...and {} more.", all.len() - MAX_PLAYLISTS);
        }
        Ok(out.trim_end().to_string())
    }

    pub fn recently_played(&self, args: RecentArgs) -> Result<String, String> {
        let limit = limit_arg(args.limit, RECENT_DEFAULT, RECENT_MAX)?;
        let songs = self.catalogue.recent(limit).map_err(|e| format!("Recently played could not be fetched: {e:#}"))?;
        Ok(song_list("Recently played, newest first", &songs))
    }
}

/// A playlist by name: the exact name (any case) first, else the only one containing it.
pub fn pick_playlist<'a>(all: &'a [Playlist], wanted: &str) -> Result<&'a Playlist, String> {
    let w = wanted.trim().to_lowercase();
    if let Some(p) = all.iter().find(|p| p.name.trim().to_lowercase() == w) {
        return Ok(p);
    }
    let partial: Vec<&Playlist> = all.iter().filter(|p| p.name.to_lowercase().contains(&w)).collect();
    match partial.as_slice() {
        [one] => Ok(one),
        [] => {
            let names: Vec<&str> = all.iter().take(20).map(|p| p.name.as_str()).collect();
            if names.is_empty() {
                Err(format!("There is no playlist named \"{wanted}\": your library has no playlists."))
            } else {
                Err(format!("There is no playlist named \"{wanted}\". Some of yours: {}.", names.join(", ")))
            }
        }
        many => {
            let names: Vec<&str> = many.iter().take(20).map(|p| p.name.as_str()).collect();
            Err(format!("Several playlists match \"{wanted}\": {}. Give the full name.", names.join(", ")))
        }
    }
}

fn song_list(title: &str, songs: &[Song]) -> String {
    if songs.is_empty() {
        return format!("{title}: nothing found.");
    }
    let mut out = format!("{title} ({}):\n", plural(songs.len(), "song", "songs"));
    for (i, s) in songs.iter().enumerate() {
        song_line(&mut out, i + 1, s);
    }
    out.trim_end().to_string()
}

/// The player's short message as a sentence.
fn sentence(message: &str) -> String {
    let mut c = message.trim().chars();
    let mut out: String = match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => "The player refused.".into(),
    };
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

fn unexpected(r: &ControlResponse) -> String {
    format!("The player gave an unexpected answer: {}", clip(&serde_json::to_string(r).unwrap_or_default(), 200))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// Records requests and answers them like a simple player.
    #[derive(Default)]
    struct FakePlayer {
        seen: Mutex<Vec<ControlRequest>>,
        refuse: Option<&'static str>,
        down: bool,
        /// Some(n): nothing is current and `n` songs wait in the queue.
        idle_queue: Option<usize>,
    }

    impl Player for FakePlayer {
        fn request(&self, request: ControlRequest) -> Result<ControlResponse> {
            if self.down {
                anyhow::bail!("no pipe");
            }
            self.seen.lock().unwrap().push(request.clone());
            if let Some(n) = self.idle_queue {
                return Ok(match request {
                    ControlRequest::NowPlaying => ControlResponse::NowPlaying { now: None },
                    ControlRequest::Queue { limit } => ControlResponse::Queue { current: None, songs: vec![SongInfo::default(); n.min(limit)] },
                    _ => ControlResponse::Ok,
                });
            }
            Ok(match (request, self.refuse) {
                (ControlRequest::NowPlaying, _) => ControlResponse::NowPlaying {
                    now: Some(NowPlaying {
                        song: SongInfo { catalog_id: Some("1".into()), name: "Song".into(), artist: "Artist".into(), album: "Album".into(), duration_ms: 200_000 },
                        state: "playing".into(),
                        position: 83.0,
                        duration: 200.0,
                        volume_percent: 40,
                    }),
                },
                (_, Some(message)) => ControlResponse::Error { message: message.into() },
                (ControlRequest::Queue { limit }, _) => ControlResponse::Queue {
                    current: Some(0),
                    songs: (0..limit.min(3)).map(|i| SongInfo { name: format!("Q{i}"), duration_ms: 61_000, ..Default::default() }).collect(),
                },
                _ => ControlResponse::Ok,
            })
        }
    }

    impl FakePlayer {
        fn sent(&self) -> Vec<ControlRequest> {
            std::mem::take(&mut *self.seen.lock().unwrap())
        }
    }

    fn song(id: Option<&str>, name: &str) -> Song {
        Song { catalog_id: id.map(Into::into), name: name.into(), artist: "Queen".into(), album: "Opera".into(), duration_ms: 355_000, ..Song::default() }
    }

    #[derive(Default)]
    struct FakeLibrary {
        songs: Vec<Song>,
        playlists: Vec<(Playlist, Vec<Song>)>,
        broken: bool,
        searches: Mutex<Vec<(String, usize)>>,
    }

    impl Library for FakeLibrary {
        fn search(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
            if self.broken {
                anyhow::bail!("disk on fire");
            }
            self.searches.lock().unwrap().push((query.to_string(), limit));
            let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
            Ok(self.songs.iter().filter(|s| words.iter().all(|w| s.name.to_lowercase().contains(w))).take(limit).cloned().collect())
        }
        fn playlists(&self) -> Result<Vec<Playlist>> {
            Ok(self.playlists.iter().map(|(p, _)| p.clone()).collect())
        }
        fn playlist_songs(&self, playlist: &Playlist) -> Result<Vec<Song>> {
            Ok(self.playlists.iter().find(|(p, _)| p.name == playlist.name).map(|(_, s)| s.clone()).unwrap_or_default())
        }
    }

    #[derive(Default)]
    struct FakeCatalogue {
        songs: Vec<Song>,
        offline: bool,
        searches: Mutex<usize>,
    }

    impl Catalogue for FakeCatalogue {
        fn search_songs(&self, query: &str, limit: usize) -> Result<Vec<Song>> {
            if self.offline {
                anyhow::bail!("offline");
            }
            *self.searches.lock().unwrap() += 1;
            let q = query.to_lowercase();
            Ok(self.songs.iter().filter(|s| s.name.to_lowercase().contains(&q)).take(limit).cloned().collect())
        }
        fn song(&self, catalog_id: &str) -> Result<Option<Song>> {
            if self.offline {
                anyhow::bail!("offline");
            }
            Ok(self.songs.iter().find(|s| s.catalog_id.as_deref() == Some(catalog_id)).cloned())
        }
        fn recent(&self, limit: usize) -> Result<Vec<Song>> {
            Ok(self.songs.iter().take(limit).cloned().collect())
        }
    }

    type T = Tools<FakePlayer, FakeLibrary, FakeCatalogue>;

    fn tools(library: FakeLibrary, catalogue: FakeCatalogue) -> T {
        Tools::new(FakePlayer::default(), library, catalogue)
    }

    fn ids(r: &ControlRequest) -> Vec<String> {
        match r {
            ControlRequest::Play { songs, .. } | ControlRequest::Enqueue { songs, .. } => songs.iter().map(|s| s.catalog_id.clone().unwrap_or_default()).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn song_arguments_are_checked() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(target(s("  queen  "), None), Ok(Target::Query("queen".into())));
        assert_eq!(target(s("queen"), s(" 1440806041 ")), Ok(Target::Id("1440806041".into())), "the id wins");
        assert_eq!(target(s("a\nb"), s("")), Ok(Target::Query("a b".into())));
        for (q, id) in [(None, None), (s(""), s("  ")), (s("\t"), None)] {
            assert!(target(q, id).unwrap_err().contains("Give a query"));
        }
        for bad in ["../songs", "12 34", "1;2", "x".repeat(33).as_str(), "ő1"] {
            assert!(target(None, s(bad)).unwrap_err().contains("not an Apple Music catalogue id"), "{bad}");
        }
        assert!(target(s(&"word ".repeat(50)), None).unwrap_err().contains("longer than"));
        assert_eq!(limit_arg(None, 10, 25), Ok(10));
        assert_eq!(limit_arg(Some(400), 10, 25), Ok(25), "too many is clamped");
        assert!(limit_arg(Some(0), 10, 25).is_err());
        assert!(limit_arg(Some(-3), 10, 25).is_err());
        assert_eq!(percent_arg(0), Ok(0));
        assert_eq!(percent_arg(100), Ok(100));
        assert!(percent_arg(101).is_err() && percent_arg(-1).is_err() && percent_arg(300).is_err());
        assert_eq!(seconds_arg(90.5), Ok(90.5));
        assert!(seconds_arg(-1.0).is_err() && seconds_arg(f64::NAN).is_err() && seconds_arg(f64::INFINITY).is_err());
    }

    #[test]
    fn bad_arguments_never_reach_the_player() {
        let t = tools(FakeLibrary::default(), FakeCatalogue::default());
        assert!(t.play(SongArgs::default()).is_err());
        assert!(t.add_to_queue(AddArgs { catalog_id: Some("../x".into()), ..Default::default() }).is_err());
        assert!(t.seek(SeekArgs { seconds: -5.0 }).is_err());
        assert!(t.set_volume(VolumeArgs { percent: 150 }).is_err());
        assert!(t.queue(QueueArgs { limit: Some(0) }).is_err());
        assert!(t.play_playlist(PlaylistArgs { name: "  ".into() }).is_err());
        assert!(t.search_library(LibrarySearchArgs { query: " ".into(), limit: None }).is_err());
        assert!(t.player.sent().is_empty());
    }

    #[test]
    fn play_takes_the_library_first_and_queues_the_other_matches() {
        let library = FakeLibrary {
            songs: vec![song(Some("10"), "Bohemian Rhapsody"), song(None, "Bohemian Upload"), song(Some("11"), "Bohemian Rhapsody (Live)")],
            ..Default::default()
        };
        let catalogue = FakeCatalogue { songs: vec![song(Some("99"), "Bohemian Rhapsody")], ..Default::default() };
        let t = tools(library, catalogue);
        let said = t.play(SongArgs { query: Some("bohemian".into()), catalog_id: None }).unwrap();
        assert_eq!(said, "Playing \"Bohemian Rhapsody\" by Queen, from Opera (from your library), with 1 more match queued after it.");
        let sent = t.player.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(ids(&sent[0]), ["10", "11"], "the best match first, unplayable songs left out");
        assert!(matches!(sent[0], ControlRequest::Play { start: 0, .. }));
        assert_eq!(*t.catalogue.searches.lock().unwrap(), 0, "the catalogue is not asked when the library has it");
        assert_eq!(t.library.searches.lock().unwrap()[0], ("bohemian".to_string(), PLAY_MATCHES));
    }

    #[test]
    fn play_falls_back_to_the_catalogue_when_the_library_has_nothing_playable() {
        let library = FakeLibrary { songs: vec![song(None, "Mystery Upload")], ..Default::default() };
        let catalogue = FakeCatalogue { songs: vec![song(Some("77"), "Mystery Song"), song(Some("78"), "Mystery Song 2")], ..Default::default() };
        let t = tools(library, catalogue);
        let said = t.play(SongArgs { query: Some("mystery".into()), catalog_id: None }).unwrap();
        assert!(said.contains("from the Apple Music catalogue") && said.contains("1 more match"), "{said}");
        assert_eq!(ids(&t.player.sent()[0]), ["77", "78"]);

        // A broken library still lets the catalogue answer; nothing anywhere is an error.
        let broken = tools(FakeLibrary { broken: true, ..Default::default() }, FakeCatalogue { songs: vec![song(Some("5"), "Five")], ..Default::default() });
        assert!(broken.play(SongArgs { query: Some("five".into()), catalog_id: None }).unwrap().contains("catalogue"));
        let nothing = tools(FakeLibrary::default(), FakeCatalogue::default());
        assert!(nothing.play(SongArgs { query: Some("zzz".into()), catalog_id: None }).unwrap_err().contains("Nothing playable matches \"zzz\""));
        let offline = tools(FakeLibrary::default(), FakeCatalogue { offline: true, ..Default::default() });
        assert!(offline.play(SongArgs { query: Some("zzz".into()), catalog_id: None }).unwrap_err().contains("could not be searched"));
        assert!(nothing.player.sent().is_empty() && offline.player.sent().is_empty());
    }

    #[test]
    fn play_by_id_looks_the_song_up_and_still_plays_when_offline() {
        let t = tools(FakeLibrary::default(), FakeCatalogue { songs: vec![song(Some("42"), "Answer")], ..Default::default() });
        assert_eq!(t.play(SongArgs { query: Some("ignored".into()), catalog_id: Some("42".into()) }).unwrap(), "Playing \"Answer\" by Queen, from Opera (by catalogue id).");
        match &t.player.sent()[0] {
            ControlRequest::Play { songs, start: 0 } => assert_eq!(songs[0].name, "Answer"),
            other => panic!("{other:?}"),
        }
        assert!(t.play(SongArgs { query: None, catalog_id: Some("43".into()) }).unwrap_err().contains("no Apple Music song"));
        let offline = tools(FakeLibrary::default(), FakeCatalogue { offline: true, ..Default::default() });
        assert!(offline.play(SongArgs { query: None, catalog_id: Some("42".into()) }).is_ok());
        assert_eq!(ids(&offline.player.sent()[0]), ["42"]);
    }

    #[test]
    fn add_to_queue_sends_the_best_match_next_or_last() {
        let library = FakeLibrary { songs: vec![song(Some("1"), "One"), song(Some("2"), "One More")], ..Default::default() };
        let t = tools(library, FakeCatalogue::default());
        assert!(t.add_to_queue(AddArgs { query: Some("one".into()), next: Some(true), ..Default::default() }).unwrap().contains("to play next"));
        assert!(t.add_to_queue(AddArgs { query: Some("one".into()), ..Default::default() }).unwrap().contains("end of the queue"));
        let sent = t.player.sent();
        assert!(matches!(&sent[0], ControlRequest::Enqueue { next: true, songs } if songs.len() == 1));
        assert!(matches!(&sent[1], ControlRequest::Enqueue { next: false, .. }));
        assert_eq!(ids(&sent[0]), ["1"]);
    }

    #[test]
    fn play_playlist_finds_it_by_name_any_case_and_plays_it_in_order() {
        let pl = |name: &str| Playlist { name: name.into(), library_id: Some(format!("p.{name}")), track_count: Some(3), ..Default::default() };
        let library = FakeLibrary {
            playlists: vec![
                (pl("Road Trip"), vec![song(None, "Upload"), song(Some("1"), "A"), song(Some("2"), "B")]),
                (pl("Road Trip 2"), vec![song(Some("3"), "C")]),
                (pl("Chill"), vec![song(None, "X")]),
            ],
            ..Default::default()
        };
        let t = tools(library, FakeCatalogue::default());
        let said = t.play_playlist(PlaylistArgs { name: "road TRIP".into() }).unwrap();
        assert_eq!(said, "Playing the playlist \"Road Trip\": 2 songs (1 song not playable, skipped), starting with \"A\" by Queen, from Opera.");
        assert!(matches!(t.player.seen.lock().unwrap()[0], ControlRequest::Play { start: 0, .. }), "from its first song");
        assert_eq!(ids(&t.player.sent()[0]), ["", "1", "2"], "in playlist order; the player skips what it cannot play");
        assert!(t.play_playlist(PlaylistArgs { name: "trip 2".into() }).is_ok(), "a unique partial name");
        t.player.sent();
        assert!(t.play_playlist(PlaylistArgs { name: "road".into() }).unwrap_err().contains("Several playlists match"));
        assert!(t.play_playlist(PlaylistArgs { name: "metal".into() }).unwrap_err().contains("Some of yours: Road Trip, Road Trip 2, Chill"));
        assert!(t.play_playlist(PlaylistArgs { name: "chill".into() }).unwrap_err().contains("no playable songs"));
        assert!(t.player.sent().is_empty());
    }

    #[test]
    fn player_commands_report_what_plays_and_pass_refusals_on() {
        let t = tools(FakeLibrary::default(), FakeCatalogue::default());
        assert_eq!(t.now_playing().unwrap(), "Playing \"Song\" by Artist, from Album: 1:23 of 3:20, volume 40%.");
        assert_eq!(t.next().unwrap(), "Skipped to the next song. Playing \"Song\" by Artist, from Album: 1:23 of 3:20, volume 40%.");
        assert!(t.seek(SeekArgs { seconds: 75.0 }).unwrap().starts_with("Moved to 1:15."));
        assert_eq!(t.set_volume(VolumeArgs { percent: 35 }).unwrap(), "Volume set to 35%.");
        assert!(t.pause().unwrap().starts_with("Paused."));
        assert!(t.resume().unwrap().starts_with("Resumed."));
        assert!(t.previous().unwrap().starts_with("Went back."));
        let sent = t.player.sent();
        assert!(sent.contains(&ControlRequest::Seek { seconds: 75.0 }));
        assert!(sent.contains(&ControlRequest::SetVolume { percent: 35 }));
        let q = t.queue(QueueArgs { limit: None }).unwrap();
        assert_eq!(q, "The queue from the current song on (3 songs):\n1. \"Q0\" (1:01) [current]\n2. \"Q1\" (1:01)\n3. \"Q2\" (1:01)");
        assert_eq!(t.player.sent(), [ControlRequest::Queue { limit: QUEUE_DEFAULT }]);
        t.queue(QueueArgs { limit: Some(10_000) }).unwrap();
        assert_eq!(t.player.sent(), [ControlRequest::Queue { limit: QUEUE_MAX }]);

        let refusing = Tools::new(FakePlayer { refuse: Some("end of the queue"), ..Default::default() }, FakeLibrary::default(), FakeCatalogue::default());
        assert_eq!(refusing.next().unwrap_err(), "End of the queue.");
        // A player too busy to answer in time may still do it: the advice is to look, not retry.
        let busy = Tools::new(FakePlayer { refuse: Some("the player is busy; the request may still take effect"), ..Default::default() }, FakeLibrary::default(), FakeCatalogue::default());
        let said = busy.next().unwrap_err();
        assert!(said.starts_with("The player is busy; the request may still take effect.") && said.contains("before trying again"), "{said}");
        let down = Tools::new(FakePlayer { down: true, ..Default::default() }, FakeLibrary::default(), FakeCatalogue::default());
        assert!(down.pause().unwrap_err().starts_with("The player could not be reached: no pipe"));
    }

    #[test]
    fn now_playing_with_nothing_current_says_whether_songs_wait_in_the_queue() {
        let idle = |n| Tools::new(FakePlayer { idle_queue: Some(n), ..Default::default() }, FakeLibrary::default(), FakeCatalogue::default());
        assert_eq!(idle(0).now_playing().unwrap(), "Nothing is playing, and the queue is empty.");
        assert_eq!(idle(1).now_playing().unwrap(), "Nothing is playing. 1 song is queued; resume starts it.");
        let t = idle(3);
        assert_eq!(t.now_playing().unwrap(), "Nothing is playing. 3 songs are queued; resume starts them.");
        assert_eq!(t.player.sent(), [ControlRequest::NowPlaying, ControlRequest::Queue { limit: QUEUE_MAX }]);
        assert_eq!(idle(10_000).now_playing().unwrap(), "Nothing is playing. 500 or more songs are queued; resume starts them.");
    }

    #[test]
    fn searches_list_songs_with_their_ids() {
        let library = FakeLibrary { songs: vec![song(Some("10"), "Love"), song(None, "Love Upload")], ..Default::default() };
        let catalogue = FakeCatalogue { songs: (0..40).map(|i| song(Some(&format!("{i}")), &format!("Love {i}"))).collect(), ..Default::default() };
        let t = tools(library, catalogue);
        let lib = t.search_library(LibrarySearchArgs { query: "love".into(), limit: None }).unwrap();
        assert_eq!(
            lib,
            "Your library, \"love\" (2 songs):\n1. \"Love\" by Queen, from Opera (5:55) [catalog_id 10]\n2. \"Love Upload\" by Queen, from Opera (5:55) [not playable: not in the Apple Music catalogue]"
        );
        let cat = t.search_catalog(CatalogSearchArgs { query: "love".into(), limit: Some(100) }).unwrap();
        assert!(cat.starts_with("The Apple Music catalogue, \"love\" (25 songs):"), "clamped to 25: {cat}");
        assert!(t.search_library(LibrarySearchArgs { query: "nope".into(), limit: None }).unwrap().ends_with("nothing found."));
        assert!(t.recently_played(RecentArgs { limit: Some(3) }).unwrap().contains("(3 songs)"));
        assert!(t.player.sent().is_empty(), "searching never touches the player");
    }

    #[test]
    fn list_playlists_names_them_all() {
        let library = FakeLibrary {
            playlists: (0..600).map(|i| (Playlist { name: format!("List {i}"), track_count: Some(i), ..Default::default() }, Vec::new())).collect(),
            ..Default::default()
        };
        let t = tools(library, FakeCatalogue::default());
        let out = t.list_playlists().unwrap();
        assert!(out.starts_with("Your playlists (600):\n- List 0 (0 songs)\n- List 1 (1 song)\n"), "{}", clip(&out, 100));
        assert!(out.ends_with("...and 100 more."));
        assert!(tools(FakeLibrary::default(), FakeCatalogue::default()).list_playlists().unwrap().contains("no playlists"));
    }

    #[test]
    fn the_largest_plausible_inputs_stay_within_budget() {
        let _budget = crate::budget_lock();
        // A 50,000-song library searched for a word in every title, a 10,000-song playlist
        // played, and 10,000 playlists listed.
        let songs: Vec<Song> = (0..50_000).map(|i| song(Some(&i.to_string()), &format!("Track {i}"))).collect();
        let big: Vec<Song> = songs[..10_000].to_vec();
        let library = FakeLibrary {
            songs,
            playlists: (0..10_000).map(|i| (Playlist { name: format!("Mix {i}"), track_count: Some(10), ..Default::default() }, if i == 0 { big.clone() } else { Vec::new() })).collect(),
            ..Default::default()
        };
        let t = tools(library, FakeCatalogue::default());
        let start = Instant::now();
        let said = t.play(SongArgs { query: Some("track".into()), catalog_id: None }).unwrap();
        let listed = t.search_library(LibrarySearchArgs { query: "track".into(), limit: Some(1_000) }).unwrap();
        let played = t.play_playlist(PlaylistArgs { name: "mix 0".into() }).unwrap();
        let lists = t.list_playlists().unwrap();
        let took = start.elapsed();
        assert!(said.contains("49 more matches"), "{said}");
        assert!(listed.contains("(100 songs)"));
        assert!(played.contains("10000 songs"), "{played}");
        assert!(lists.contains("...and 9500 more."));
        assert_eq!(ids(&t.player.sent()[1]).len(), 10_000);
        eprintln!("largest inputs: {took:?}");
        assert!(took < Duration::from_millis(500), "{took:?}");
    }
}
