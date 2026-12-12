//! Remote control of a running player (the `prestissimo` TUI, or `prestissimo --headless`) over a local named pipe,
//! one JSON object per line: a [`ControlRequest`] in, a [`ControlResponse`] out. `prestissimo-mcp` uses it
//! to let AI clients (Claude Code, Codex, Claude Desktop, claude.ai) drive playback.
//!
//! Only player and queue operations go through the player: library search (SQLite, read
//! concurrently), catalogue search and other Apple queries are done by the client itself, so the
//! player's UI thread never waits on the network. Lyrics are never part of this protocol.

use serde::{Deserialize, Serialize};

/// The pipe name for the current Windows user.
pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    let safe: String = user.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!(r"\\.\pipe\prestissimo-control-{safe}")
}

/// A song as the control protocol carries it (enough to queue, show and play it).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SongInfo {
    /// The catalogue id playback uses; songs without one cannot be played.
    pub catalog_id: Option<String>,
    pub name: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NowPlaying {
    pub song: SongInfo,
    /// "playing", "paused", "loading" or "stopped".
    pub state: String,
    pub position: f64,
    pub duration: f64,
    pub volume_percent: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlRequest {
    NowPlaying,
    /// Replace the queue with `songs` and play `songs[start]`.
    Play { songs: Vec<SongInfo>, start: usize },
    /// Add songs after the current one (`next`) or at the end of the queue.
    Enqueue { songs: Vec<SongInfo>, next: bool },
    Pause,
    Resume,
    TogglePause,
    Next,
    Previous,
    Seek { seconds: f64 },
    SetVolume { percent: u8 },
    /// The queue from the current song on, at most `limit` songs.
    Queue { limit: usize },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlResponse {
    Ok,
    NowPlaying { now: Option<NowPlaying> },
    /// `current` indexes `songs` (the queue from the current song on starts at 0).
    Queue { current: Option<usize>, songs: Vec<SongInfo> },
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_round_trip() {
        let r = ControlRequest::Play { songs: vec![SongInfo { catalog_id: Some("1".into()), name: "A".into(), ..Default::default() }], start: 0 };
        let line = serde_json::to_string(&r).unwrap();
        assert!(line.starts_with(r#"{"op":"play""#), "{line}");
        assert_eq!(serde_json::from_str::<ControlRequest>(&line).unwrap(), r);
        let e = ControlResponse::Error { message: "x".into() };
        assert_eq!(serde_json::from_str::<ControlResponse>(&serde_json::to_string(&e).unwrap()).unwrap(), e);
        assert!(pipe_name().starts_with(r"\\.\pipe\prestissimo-control-"));
    }
}
