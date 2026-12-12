//! The engine protocol: the `prestissimo` TUI drives `prestissimo-engine serve` over its stdin/stdout, one JSON
//! object per line. Commands go in, events come out. stderr is free-form logging.
//!
//! The engine is a separate process because Windows' PlayReady stack starts a display-polling
//! watchdog thread that lives until its process exits: the engine runs only while music plays
//! (plus a short grace period after pausing) and exits when idle.

use serde::{Deserialize, Serialize};

pub mod control;

/// The fatal [`Event::Error`] message when Apple refuses the user's sign-in (expired, signed out).
/// The player answers it by opening Apple's sign-in window.
pub const SIGN_IN_REFUSED: &str = "Apple Music did not accept your sign-in";
/// The fatal [`Event::Error`] message when there is no sign-in at all yet.
pub const SIGN_IN_MISSING: &str = "You are not signed in to Apple Music";

/// Whether a fatal error message means "sign in" (as opposed to, say, PlayReady being unavailable).
pub fn needs_sign_in(message: &str) -> bool {
    message == SIGN_IN_REFUSED || message == SIGN_IN_MISSING
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    /// Play a catalogue song from `position` seconds (0 if absent), replacing what is playing.
    Play { catalog_id: String, position: Option<f64> },
    Pause,
    Resume,
    Seek { position: f64 },
    /// 0.0..=1.0
    SetVolume { volume: f64 },
    /// Stop playback; the engine stays up for its idle grace period.
    Stop,
    /// Warm these songs (stream lookup, license, first audio bytes) so playing them is instant.
    /// Replaces the previous prefetch set.
    Prefetch { catalog_ids: Vec<String> },
    /// Get ready without a sound: prepare this song and run its protected pipeline for a moment
    /// at volume 0, so Windows' one-time protected-path warm-up (seconds, once per engine
    /// process) is paid before the first real Play. A Play that arrives meanwhile takes over.
    Warm { catalog_id: String },
    /// Exit now.
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The engine is up; `startup_ms` covers client and PlayReady module start.
    Ready { startup_ms: u64 },
    Loading { catalog_id: String },
    /// Playback started (or resumed). `first_audio_ms` is set on a fresh start: ms from the
    /// Play command to the first audio.
    Playing { catalog_id: String, position: f64, duration: f64, first_audio_ms: Option<u64> },
    Paused { catalog_id: String, position: f64 },
    /// Sent about four times a second while playing.
    Position { catalog_id: String, position: f64, duration: f64 },
    Ended { catalog_id: String },
    Prefetched { catalog_id: String },
    /// No speakers or headphones are active; playback waits for one.
    NoOutputDevice,
    /// Something failed: about the song `catalog_id`, or the engine itself when None.
    Error {
        catalog_id: Option<String>,
        message: String,
        /// The engine cannot play any song until the user acts: Apple refused the sign-in token,
        /// none is set up, or Windows' PlayReady is not available. The engine exits right after
        /// (a later Play starts a fresh one), and the app sends nothing more by itself. Lines
        /// from engines that predate the field read as false: an error about one song.
        #[serde(default)]
        fatal: bool,
    },
    /// The engine is exiting (idle timeout, Shutdown, a fatal error, or a start-up that failed).
    /// Its process ends within seconds; the link kills one that does not.
    Exiting { reason: String },
    /// Warm-up done: the next Play needs no protected-path warm-up. `ms` since the Warm command.
    Warmed { catalog_id: String, ms: u64 },
}

/// One protocol line (no trailing newline).
pub fn encode<T: Serialize>(msg: &T) -> String {
    serde_json::to_string(msg).expect("protocol messages always serialize")
}

pub fn decode<'a, T: Deserialize<'a>>(line: &'a str) -> serde_json::Result<T> {
    serde_json::from_str(line.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_round_trip_and_are_tagged() {
        let c = Command::Play { catalog_id: "1097863108".into(), position: None };
        let line = encode(&c);
        assert_eq!(line, r#"{"cmd":"play","catalog_id":"1097863108","position":null}"#);
        assert_eq!(decode::<Command>(&line).unwrap(), c);
        let e = Event::Position { catalog_id: "1".into(), position: 1.5, duration: 200.0 };
        assert_eq!(decode::<Event>(&encode(&e)).unwrap(), e);
        assert!(decode::<Command>(r#"{"cmd":"explode"}"#).is_err());
        let w = Command::Warm { catalog_id: "7".into() };
        assert_eq!(encode(&w), r#"{"cmd":"warm","catalog_id":"7"}"#);
        let d = Event::Warmed { catalog_id: "7".into(), ms: 3100 };
        assert_eq!(decode::<Event>(&encode(&d)).unwrap(), d);
    }

    #[test]
    fn an_error_line_without_the_fatal_field_is_about_one_song() {
        // As engines before the field wrote it.
        let old = r#"{"event":"error","catalog_id":"5","message":"license HTTP 500: busy"}"#;
        assert_eq!(
            decode::<Event>(old).unwrap(),
            Event::Error { catalog_id: Some("5".into()), message: "license HTTP 500: busy".into(), fatal: false }
        );
        let fatal = Event::Error { catalog_id: None, message: "no sign-in".into(), fatal: true };
        let line = encode(&fatal);
        assert_eq!(line, r#"{"event":"error","catalog_id":null,"message":"no sign-in","fatal":true}"#);
        assert_eq!(decode::<Event>(&line).unwrap(), fatal);
        assert!(decode::<Event>(r#"{"event":"error","catalog_id":null,"message":"x","fatal":"yes"}"#).is_err());
    }

    #[test]
    fn budget_a_long_session_of_error_lines_decodes_quickly() {
        // Largest plausible input: an error per second for four hours, half of them in the old
        // form without `fatal`, each with a 2 KB message.
        let msg = "x".repeat(2048);
        let lines: Vec<String> = (0..4 * 3600)
            .map(|i| {
                if i % 2 == 0 {
                    format!(r#"{{"event":"error","catalog_id":"{i}","message":"{msg}"}}"#)
                } else {
                    encode(&Event::Error { catalog_id: None, message: msg.clone(), fatal: i % 3 == 0 })
                }
            })
            .collect();
        let t = std::time::Instant::now();
        let fatal = lines
            .iter()
            .filter(|l| matches!(decode::<Event>(l), Ok(Event::Error { fatal: true, .. })))
            .count();
        let took = t.elapsed();
        assert_eq!(fatal, (0..4 * 3600).filter(|i| i % 2 == 1 && i % 3 == 0).count());
        assert!(took < std::time::Duration::from_millis(500), "decoding {} error lines took {took:?}", lines.len());
    }
}
