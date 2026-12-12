# am-mcp

`am-mcp` is the MCP server for amtui, the native Apple Music player for Windows. It lets AI
clients (Claude Code, Codex, Claude Desktop) control playback: play a song or a playlist, pause,
skip, seek, change the volume, look at the queue, and search your library or the Apple Music
catalogue.

It speaks MCP over stdio. The client starts it; you never run it by hand.

## How it works

- Playback goes to the running player over its control pipe (`\\.\pipe\amtui-control-<user>`,
  local connections only). That player is the `am` TUI when it is open.
- When no player is running, a playback tool starts one: `am.exe --headless` (the player
  without a window), found next to `am-mcp.exe` or at the path in the `AM_PLAYER` environment
  variable. It keeps playing after the AI client closes, and exits by itself after 15 minutes
  with nothing playing and no request. Its startup failures go to
  `%LOCALAPPDATA%\amtui\headless.log`.
- Searches never go through the player: the local library (`%LOCALAPPDATA%\amtui\library.db`,
  synced by `am`) is read directly, and the catalogue is asked directly.
- Nothing is touched at startup. The handshake is answered in milliseconds; the library is
  opened read-only for each tool call that needs it and closed after (so it never pins the file
  while the player rebuilds or replaces it), and Apple Music is contacted on the first catalogue
  tool.
- There is no lyrics tool, on purpose.
- A player that does not answer a command within 3 seconds says it is busy. The command is still
  queued in the player and may run, so a busy answer means "check `now_playing`", not "try again".
- The player starts with none of am-mcp's handles (only NUL for its standard streams), so the AI
  client sees am-mcp exit at once even while the player it started plays on.
- Only your own account can open the control pipe, and am-mcp opens it at the identification
  level, so whatever serves the pipe can never act as you.
- am-mcp never creates the library: until `am` has synced one, library searches find nothing.

## Tools

| Tool | Arguments | What it does |
| --- | --- | --- |
| `now_playing` | none | The current song, playing/paused/loading, position, length, volume. |
| `play` | `query` or `catalog_id` | Plays the best match now: your library first, then the catalogue. The other matches are queued after it. Replaces the queue. |
| `play_playlist` | `name` | Plays a library playlist by name (any case; a unique part of the name works too), from its first song, in playlist order. When the player's shuffle is on, the songs after the first are shuffled. |
| `pause` | none | Pauses. |
| `resume` | none | Resumes, or starts the queue when nothing has played yet. |
| `next` | none | Skips to the next song. |
| `previous` | none | Goes back a song (restarts the song after its first 3 seconds). |
| `seek` | `seconds` | Moves to a position in the current song. |
| `set_volume` | `percent` (0 to 100) | Sets the volume. |
| `queue` | `limit` (default 20, at most 500) | Lists the queue from the current song on. |
| `add_to_queue` | `query` or `catalog_id`, `next` | Adds the best match after the current song (`next: true`) or at the end. |
| `search_library` | `query`, `limit` (default 10, at most 100) | Searches your library; each result shows its `catalog_id`. |
| `search_catalog` | `query`, `limit` (default 10, at most 25) | Searches the Apple Music catalogue. |
| `list_playlists` | none | Your library playlists with their song counts. |
| `recently_played` | `limit` (default 10, at most 50) | Your most recently played tracks, newest first. |

When both `query` and `catalog_id` are given, `catalog_id` is used.

## Install

`install.ps1` at the repository root builds everything and puts `am`, `am-engine` and `am-mcp`
on your PATH; see docs/setup.md. To build by hand, from the repository root:

```powershell
.\build.ps1 build --release
```

This puts `am.exe`, `am-engine.exe` and `am-mcp.exe` together in `target\release`. Keep them in
one folder (or set `AM_PLAYER` to the full path of `am.exe`).

## Register it

The easy way:

```powershell
am connect claude-code      # or: codex, claude-desktop
am connect --list           # where amtui is registered
```

`am connect` backs up the client's configuration first and changes only the `amtui` entry. To do
it by hand instead, below, `<path>` is the folder holding `am-mcp.exe`, for example
`C:\Users\you\PycharmProjects\amtui\target\release`.

### Claude Code

```powershell
claude mcp add amtui -- <path>\am-mcp.exe
```

Add `--scope user` before `amtui` to have it in every project. Check it with `claude mcp list`.

### Codex

In `~/.codex/config.toml` (`%USERPROFILE%\.codex\config.toml`):

```toml
[mcp_servers.amtui]
command = '<path>\am-mcp.exe'
args = []
# Only needed when am.exe is not next to am-mcp.exe:
# env = { AM_PLAYER = 'C:\somewhere\am.exe' }
```

### Claude Desktop

In `%APPDATA%\Claude\claude_desktop_config.json` (Settings, Developer, Edit Config), then restart
Claude Desktop:

```json
{
  "mcpServers": {
    "amtui": {
      "command": "<path>\\am-mcp.exe",
      "args": []
    }
  }
}
```

Backslashes are doubled in JSON.

## Apple Music token

The catalogue tools (`search_catalog`, `recently_played`, `play` when your library has no match,
`play` by `catalog_id`) and playback itself need your Apple Music user token, the same one `am`
uses: the `media-user-token` cookie from music.apple.com, saved as the only line of

```
%APPDATA%\amtui\user-token.txt
```

(or in the `AM_USER_TOKEN` environment variable). am-mcp never prints, logs or returns it.

## Environment

| Variable | Meaning |
| --- | --- |
| `AM_PLAYER` | Full path of `am.exe`, when it is not next to `am-mcp.exe`. |
| `AM_USER_TOKEN` | The Apple Music user token, instead of the file above. |

## Tests

```powershell
.\build.ps1 test --release -p am-mcp
```

They cover argument checks, library-first song resolution (with fake library, catalogue and
player), the pipe client against a fake pipe server (reuse, reconnecting, never resending a
request the player may have received, starting a player and waiting for it, the identification
level), a started process inheriting none of am-mcp's handles, the built binary answering
`initialize` over stdio within 200 ms, and the built binary's stdout ending as soon as it exits
although the player it started (the `stand_in_player` example) runs on.
