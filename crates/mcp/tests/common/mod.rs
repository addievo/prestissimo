//! Fakes shared by the relay tests: a player, a library and a catalogue that answer at once and
//! the same way every time, so two servers given the same calls must give the same answers.

#![allow(dead_code)]

use prestissimo_apple::{Playlist, Song};
use prestissimo_mcp::player::Player;
use prestissimo_mcp::server::AmServer;
use prestissimo_mcp::sources::{Catalogue, Library};
use prestissimo_protocol::control::{ControlRequest, ControlResponse, NowPlaying, SongInfo};
use std::sync::{Arc, Mutex};

/// Records what it is asked; answers like an idle-free player.
#[derive(Clone, Default)]
pub struct FakePlayer {
    pub seen: Arc<Mutex<Vec<ControlRequest>>>,
}

impl FakePlayer {
    pub fn requests(&self) -> Vec<ControlRequest> {
        self.seen.lock().unwrap().clone()
    }
}

impl Player for FakePlayer {
    fn request(&self, request: ControlRequest) -> anyhow::Result<ControlResponse> {
        self.seen.lock().unwrap().push(request.clone());
        Ok(match request {
            ControlRequest::NowPlaying => ControlResponse::NowPlaying {
                now: Some(NowPlaying {
                    song: SongInfo {
                        catalog_id: Some("1440806041".into()),
                        name: "Bohemian Rhapsody".into(),
                        artist: "Queen".into(),
                        album: "A Night at the Opera".into(),
                        duration_ms: 354_000,
                    },
                    state: "playing".into(),
                    position: 83.0,
                    duration: 354.0,
                    volume_percent: 40,
                }),
            },
            ControlRequest::Queue { limit } => ControlResponse::Queue {
                current: Some(0),
                songs: (0..limit.min(500))
                    .map(|i| SongInfo {
                        catalog_id: Some(format!("{}", 1_000_000 + i)),
                        name: format!("Queued song {i}"),
                        artist: format!("Artist {}", i % 37),
                        album: format!("Album {}", i % 11),
                        duration_ms: 180_000 + i as u32,
                    })
                    .collect(),
            },
            _ => ControlResponse::Ok,
        })
    }
}

pub fn song(n: usize) -> Song {
    Song {
        catalog_id: Some(format!("{}", 2_000_000 + n)),
        name: format!("Song {n}"),
        artist: format!("Artist {n}"),
        album: format!("Album {n}"),
        duration_ms: 200_000,
        ..Song::default()
    }
}

pub struct FakeLibrary;

impl Library for FakeLibrary {
    fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<Song>> {
        if query.contains("nothing") {
            return Ok(Vec::new());
        }
        Ok((0..limit.min(7)).map(song).collect())
    }
    fn playlists(&self) -> anyhow::Result<Vec<Playlist>> {
        Ok(vec![
            Playlist { library_id: Some("p.1".into()), name: "Chill".into(), track_count: Some(3), ..Playlist::default() },
            Playlist { library_id: Some("p.2".into()), name: "Running".into(), track_count: Some(2), ..Playlist::default() },
        ])
    }
    fn playlist_songs(&self, _playlist: &Playlist) -> anyhow::Result<Vec<Song>> {
        Ok((10..13).map(song).collect())
    }
}

pub struct FakeCatalogue;

impl Catalogue for FakeCatalogue {
    fn search_songs(&self, _query: &str, limit: usize) -> anyhow::Result<Vec<Song>> {
        Ok((100..100 + limit.min(25)).map(song).collect())
    }
    fn song(&self, catalog_id: &str) -> anyhow::Result<Option<Song>> {
        Ok(Some(Song { catalog_id: Some(catalog_id.into()), name: "By id".into(), ..song(0) }))
    }
    fn recent(&self, limit: usize) -> anyhow::Result<Vec<Song>> {
        Ok((200..200 + limit.min(50)).map(song).collect())
    }
}

/// A server over the fakes, and its player (to see what it was asked).
pub fn fake_server() -> (AmServer, FakePlayer) {
    let player = FakePlayer::default();
    (AmServer::with(player.clone(), FakeLibrary, FakeCatalogue), player)
}
