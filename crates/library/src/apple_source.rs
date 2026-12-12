//! The real sync source: the user's Apple Music library through prestissimo_apple's client.

use crate::LibrarySource;
use prestissimo_apple::{Album, Client, Playlist, Song};

impl LibrarySource for Client {
    fn songs(&self, progress: &mut dyn FnMut(usize, Option<usize>)) -> anyhow::Result<Vec<Song>> {
        self.library_songs(progress)
    }
    fn albums(&self) -> anyhow::Result<Vec<Album>> {
        self.library_albums()
    }
    fn playlists(&self) -> anyhow::Result<Vec<Playlist>> {
        self.library_playlists()
    }
    fn playlist_tracks(&self, playlist: &Playlist) -> anyhow::Result<Vec<Song>> {
        Client::playlist_tracks(self, playlist)
    }
}
