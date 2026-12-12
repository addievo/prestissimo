//! The MCP face of [`crate::tools`]: one rmcp tool per method, each run on a blocking thread
//! (pipe, SQLite and HTTP calls all block) so the transport never stalls.
//!
//! This handler is the only implementation of the protocol: `prestissimo-mcp` serves it over stdio and
//! `prestissimo-relay` serves the same handler for each message from claude.ai (see [`crate::dispatch`]).

use crate::player::{PipeClient, Player};
use crate::sources::{AppleCatalogue, Catalogue, Library, LocalLibrary};
use crate::tools::*;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use std::sync::Arc;

/// The tools over any player, library and catalogue (the real ones, or fakes in tests).
pub type ServerTools = Tools<Box<dyn Player>, Box<dyn Library>, Box<dyn Catalogue>>;

#[derive(Clone)]
pub struct AmServer {
    tools: Arc<ServerTools>,
    tool_router: ToolRouter<Self>,
}

impl AmServer {
    /// Builds the server without touching the player, the library or the network.
    pub fn new(tools: ServerTools) -> Self {
        AmServer { tools: Arc::new(tools), tool_router: Self::tool_router() }
    }

    /// The server over the user's player (started when needed), library and catalogue.
    pub fn real() -> Self {
        Self::with(PipeClient::new(), LocalLibrary::new(prestissimo_library::default_path()), AppleCatalogue::default())
    }

    /// The server over the given player, library and catalogue.
    pub fn with(player: impl Player + 'static, library: impl Library + 'static, catalogue: impl Catalogue + 'static) -> Self {
        Self::new(Tools::new(Box::new(player), Box::new(library), Box::new(catalogue)))
    }

    async fn run<F>(&self, f: F) -> Result<String, String>
    where
        F: FnOnce(&ServerTools) -> Result<String, String> + Send + 'static,
    {
        let tools = self.tools.clone();
        match tokio::task::spawn_blocking(move || f(&tools)).await {
            Ok(result) => result,
            Err(e) => Err(format!("The tool failed: {e}")),
        }
    }
}

#[tool_router]
impl AmServer {
    #[tool(
        description = "What the player is doing now: the current song (title, artist, album), whether it is playing, paused or loading, the position, the length and the volume.",
        annotations(title = "Now playing", read_only_hint = true)
    )]
    async fn now_playing(&self) -> Result<String, String> {
        self.run(|t| t.now_playing()).await
    }

    #[tool(
        description = "Play a song now. Give query (search words: title, artist, album) or catalog_id (from a search result). The user's library is searched first, then the Apple Music catalogue; the best match plays and the other matches are queued after it. Replaces the current queue.",
        annotations(title = "Play a song", read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    async fn play(&self, Parameters(args): Parameters<SongArgs>) -> Result<String, String> {
        self.run(move |t| t.play(args)).await
    }

    #[tool(
        description = "Play one of the user's library playlists by its name (case does not matter; a unique part of the name also works), from its first song. The queue becomes the playlist in its own order; when the player's shuffle is on, the songs after the first are shuffled. Replaces the current queue.",
        annotations(title = "Play a playlist", read_only_hint = false, destructive_hint = false)
    )]
    async fn play_playlist(&self, Parameters(args): Parameters<PlaylistArgs>) -> Result<String, String> {
        self.run(move |t| t.play_playlist(args)).await
    }

    #[tool(
        description = "Pause playback. If the player answers that it is busy, the command may still happen: check now_playing before trying again.",
        annotations(title = "Pause", read_only_hint = false, destructive_hint = false, idempotent_hint = true)
    )]
    async fn pause(&self) -> Result<String, String> {
        self.run(|t| t.pause()).await
    }

    #[tool(
        description = "Resume playback (or start the queue when nothing has played yet).",
        annotations(title = "Resume", read_only_hint = false, destructive_hint = false, idempotent_hint = true)
    )]
    async fn resume(&self) -> Result<String, String> {
        self.run(|t| t.resume()).await
    }

    #[tool(
        description = "Skip to the next song in the queue. If the player answers that it is busy, the skip may still happen: check now_playing before trying again, or two songs are skipped.",
        annotations(title = "Next song", read_only_hint = false, destructive_hint = false)
    )]
    async fn next(&self) -> Result<String, String> {
        self.run(|t| t.next()).await
    }

    #[tool(
        description = "Go back to the previous song (after the first three seconds of a song, restart it instead, like a player's back button).",
        annotations(title = "Previous song", read_only_hint = false, destructive_hint = false)
    )]
    async fn previous(&self) -> Result<String, String> {
        self.run(|t| t.previous()).await
    }

    #[tool(
        description = "Move to a position in the current song, in seconds from its start.",
        annotations(title = "Seek", read_only_hint = false, destructive_hint = false, idempotent_hint = true)
    )]
    async fn seek(&self, Parameters(args): Parameters<SeekArgs>) -> Result<String, String> {
        self.run(move |t| t.seek(args)).await
    }

    #[tool(
        description = "Set the player's volume, from 0 (silent) to 100 (full).",
        annotations(title = "Set volume", read_only_hint = false, destructive_hint = false, idempotent_hint = true)
    )]
    async fn set_volume(&self, Parameters(args): Parameters<VolumeArgs>) -> Result<String, String> {
        self.run(move |t| t.set_volume(args)).await
    }

    #[tool(description = "List the play queue from the current song on.", annotations(title = "Queue", read_only_hint = true))]
    async fn queue(&self, Parameters(args): Parameters<QueueArgs>) -> Result<String, String> {
        self.run(move |t| t.queue(args)).await
    }

    #[tool(
        description = "Add a song to the queue without interrupting what plays: right after the current song (next: true) or at the end. Give query (search words; library first, then the catalogue) or catalog_id.",
        annotations(title = "Add to queue", read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    async fn add_to_queue(&self, Parameters(args): Parameters<AddArgs>) -> Result<String, String> {
        self.run(move |t| t.add_to_queue(args)).await
    }

    #[tool(
        description = "Search the user's Apple Music library (synced locally) for songs by title, artist or album words. Lists each song with its catalog_id for play or add_to_queue.",
        annotations(title = "Search the library", read_only_hint = true)
    )]
    async fn search_library(&self, Parameters(args): Parameters<LibrarySearchArgs>) -> Result<String, String> {
        self.run(move |t| t.search_library(args)).await
    }

    #[tool(
        description = "Search the whole Apple Music catalogue for songs. Lists each song with its catalog_id for play or add_to_queue.",
        annotations(title = "Search Apple Music", read_only_hint = true, open_world_hint = true)
    )]
    async fn search_catalog(&self, Parameters(args): Parameters<CatalogSearchArgs>) -> Result<String, String> {
        self.run(move |t| t.search_catalog(args)).await
    }

    #[tool(
        description = "List the playlists in the user's library, with their song counts.",
        annotations(title = "List playlists", read_only_hint = true)
    )]
    async fn list_playlists(&self) -> Result<String, String> {
        self.run(|t| t.list_playlists()).await
    }

    #[tool(
        description = "The tracks the user played most recently on Apple Music, newest first, with their catalog_ids.",
        annotations(title = "Recently played", read_only_hint = true, open_world_hint = true)
    )]
    async fn recently_played(&self, Parameters(args): Parameters<RecentArgs>) -> Result<String, String> {
        self.run(move |t| t.recently_played(args)).await
    }
}

#[tool_handler(router = self.tool_router, name = "prestissimo", instructions = "Controls prestissimo, a native Apple Music player on this Windows PC. Playback tools start the player in the background when it is not running. To play something, call play with search words (the library is searched first, then the Apple Music catalogue) or with a catalog_id from a search result. Use play_playlist for library playlists by name and add_to_queue to queue a song. now_playing and queue report what plays. Searching never interrupts playback.")]
impl ServerHandler for AmServer {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tools on offer, as a client lists them.
    fn listed() -> Vec<rmcp::model::Tool> {
        AmServer::tool_router().list_all()
    }

    #[test]
    fn every_tool_is_listed_with_a_description_and_none_is_about_lyrics() {
        let tools = listed();
        let mut names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
        names.sort();
        let mut want = vec![
            "add_to_queue",
            "list_playlists",
            "next",
            "now_playing",
            "pause",
            "play",
            "play_playlist",
            "previous",
            "queue",
            "recently_played",
            "resume",
            "search_catalog",
            "search_library",
            "seek",
            "set_volume",
        ];
        want.sort();
        assert_eq!(names, want);
        for t in &tools {
            let description = t.description.as_deref().unwrap_or_default();
            assert!(description.len() > 10, "{} needs a description", t.name);
            let text = format!("{} {description} {}", t.name, serde_json::to_string(&t.input_schema).unwrap()).to_lowercase();
            assert!(!text.contains("lyric"), "no lyrics through remote control: {}", t.name);
            assert!(!text.contains('\u{2014}'), "no em dash in {}", t.name);
        }
        let info = AmServer::with(PipeClient::new(), LocalLibrary::new("unused.db".into()), AppleCatalogue::default()).get_info();
        let instructions = info.instructions.unwrap_or_default();
        assert!(instructions.contains("play_playlist") && !instructions.contains('\u{2014}'), "{instructions}");
        assert_eq!(info.server_info.name, "prestissimo");
    }

    #[test]
    fn schemas_describe_the_arguments() {
        let tools = listed();
        let schema = |name: &str| serde_json::to_value(&*tools.iter().find(|t| t.name == name).unwrap().input_schema).unwrap();
        let play = schema("play");
        assert!(play["properties"]["query"]["description"].as_str().unwrap().contains("library is searched first"));
        assert!(play["properties"]["catalog_id"].is_object());
        let volume = schema("set_volume");
        assert_eq!(volume["properties"]["percent"]["maximum"], 100);
        assert_eq!(volume["required"], serde_json::json!(["percent"]));
        let seek = schema("seek");
        assert_eq!(seek["required"], serde_json::json!(["seconds"]));
        let search = schema("search_catalog");
        assert_eq!(search["required"], serde_json::json!(["query"]));
        assert_eq!(search["properties"]["limit"]["maximum"], 25);
        assert_eq!(schema("now_playing")["type"], "object");
    }
}
