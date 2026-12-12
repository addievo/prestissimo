# prestissimo-mcp

`prestissimo-mcp` is the MCP server for prestissimo, the native Apple Music player for Windows. It lets AI
clients (Claude Code, Codex, Claude Desktop) control playback: play a song or a playlist, pause,
skip, seek, change the volume, look at the queue, and search your library or the Apple Music
catalogue.

It speaks MCP over stdio. The client starts it; you never run it by hand. For claude.ai (web and
mobile), `prestissimo-relay` serves the same tools through a relay in your own Cloudflare account; see
"claude.ai: prestissimo-relay" below.

## How it works

- Playback goes to the running player over its control pipe (`\\.\pipe\prestissimo-control-<user>`,
  local connections only). That player is the `prestissimo` TUI when it is open.
- When no player is running, a playback tool starts one: `prestissimo.exe --headless` (the player
  without a window), found next to `prestissimo-mcp.exe` or at the path in the `PRESTISSIMO_PLAYER` environment
  variable. It keeps playing after the AI client closes, and exits by itself after 15 minutes
  with nothing playing and no request. Its startup failures go to
  `%LOCALAPPDATA%\prestissimo\headless.log`.
- Searches never go through the player: the local library (`%LOCALAPPDATA%\prestissimo\library.db`,
  synced by `prestissimo`) is read directly, and the catalogue is asked directly.
- Nothing is touched at startup. The handshake is answered in milliseconds; the library is
  opened read-only for each tool call that needs it and closed after (so it never pins the file
  while the player rebuilds or replaces it), and Apple Music is contacted on the first catalogue
  tool.
- There is no lyrics tool, on purpose.
- A player that does not answer a command within 3 seconds says it is busy. The command is still
  queued in the player and may run, so a busy answer means "check `now_playing`", not "try again".
- The player starts with none of prestissimo-mcp's handles (only NUL for its standard streams), so the AI
  client sees prestissimo-mcp exit at once even while the player it started plays on.
- Only your own account can open the control pipe, and prestissimo-mcp opens it at the identification
  level, so whatever serves the pipe can never act as you.
- prestissimo-mcp never creates the library: until `prestissimo` has synced one, library searches find nothing.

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

`install.ps1` at the repository root builds everything and puts `prestissimo`, `prestissimo-engine`, `prestissimo-mcp`
and `prestissimo-relay` on your PATH; see docs/setup.md. To build by hand, from the repository root:

```powershell
.\build.ps1 build --release
```

This puts `prestissimo.exe`, `prestissimo-engine.exe`, `prestissimo-mcp.exe` and `prestissimo-relay.exe` together in
`target\release`. Keep them in one folder (or set `PRESTISSIMO_PLAYER` to the full path of `prestissimo.exe`).

## Register it

The easy way:

```powershell
prestissimo connect claude-code      # or: codex, claude-desktop
prestissimo connect --list           # where prestissimo is registered
```

`prestissimo connect` backs up the client's configuration first and changes only the `prestissimo` entry. To do
it by hand instead, below, `<path>` is the folder holding `prestissimo-mcp.exe`, for example
`C:\Users\you\PycharmProjects\prestissimo\target\release`.

### Claude Code

```powershell
claude mcp add prestissimo -- <path>\prestissimo-mcp.exe
```

Add `--scope user` before `prestissimo` to have it in every project. Check it with `claude mcp list`.

### Codex

In `~/.codex/config.toml` (`%USERPROFILE%\.codex\config.toml`):

```toml
[mcp_servers.prestissimo]
command = '<path>\prestissimo-mcp.exe'
args = []
# Only needed when prestissimo.exe is not next to prestissimo-mcp.exe:
# env = { PRESTISSIMO_PLAYER = 'C:\somewhere\prestissimo.exe' }
```

### Claude Desktop

In `%APPDATA%\Claude\claude_desktop_config.json` (Settings, Developer, Edit Config), then restart
Claude Desktop:

```json
{
  "mcpServers": {
    "prestissimo": {
      "command": "<path>\\prestissimo-mcp.exe",
      "args": []
    }
  }
}
```

Backslashes are doubled in JSON.

## claude.ai: prestissimo-relay

claude.ai calls connectors from Anthropic's servers, so it reaches prestissimo through a relay Worker
(`relay/`) that each user deploys to their own Cloudflare account; `prestissimo connect claude-web` does it
all (docs/setup.md). `prestissimo-relay.exe` is the PC end, built from this crate (`src/bin/prestissimo-relay.rs`,
`src/relay/`), against the fixed wire contract in docs/remote-mcp.md:

- It reads `%APPDATA%\prestissimo\relay.json` (the Worker's address and the relay secret) and refuses to
  run when other accounts can read that file. One it cannot read yet (a scanner holding it at
  sign-in, say) is tried again on the backoff schedule below.
- It keeps a WebSocket to `wss://<worker>/relay/connect` up, authenticated with the relay secret
  as a bearer token (TLS with the Mozilla roots; plain `ws://` only for a Worker on this PC, such
  as `wrangler dev`). It sends `{"type":"ping"}` every 30 seconds, takes a link that has said
  nothing for 75 seconds as dead, and reconnects after 1 second, doubling to 60, with jitter. A
  link closed with code 4000 (replaced by another prestissimo-relay) waits the longest step.
- Each `{"type":"rpc","id":...,"message":...}` is answered on its own, with the same id, by the
  same handler the stdio server runs (`src/dispatch.rs`: the message is fed to a fresh rmcp
  service over an in-memory pipe, served without a handshake), so tools, results, errors and
  protocol version negotiation are exactly those of stdio. Notifications get no answer; frames
  that are not part of the contract are ignored. At most 16 messages are worked on at once.
- It starts the player when a playback tool needs one, as prestissimo-mcp does (`prestissimo.exe` next to it).
- One runs per user (the mutex `Local\prestissimo-relay-<SID>`). It watches relay.json's folder
  (ReadDirectoryChangesW, no polling): a new relay.json relinks at once, and a removed one ends
  the link and the process.
- It logs to `%LOCALAPPDATA%\prestissimo\relay.log` (rotated at 256 KB): links, drops and their
  reasons, retries. Never a message body, a tool argument, or a secret.
- It has no window. `prestissimo-relay status` and `prestissimo-relay revoke-all` (used by `prestissimo connect`) print the
  Worker's answer as one line of JSON when their output is redirected; exit code 3 means there is
  no relay.json.

## Apple Music token

The catalogue tools (`search_catalog`, `recently_played`, `play` when your library has no match,
`play` by `catalog_id`) and playback itself need your Apple Music user token, the same one `prestissimo`
uses: the `media-user-token` cookie from music.apple.com, saved as the only line of

```
%APPDATA%\prestissimo\user-token.txt
```

(or in the `PRESTISSIMO_USER_TOKEN` environment variable). prestissimo-mcp never prints, logs or returns it.

## Environment

| Variable | Meaning |
| --- | --- |
| `PRESTISSIMO_PLAYER` | Full path of `prestissimo.exe`, when it is not next to `prestissimo-mcp.exe`. |
| `PRESTISSIMO_USER_TOKEN` | The Apple Music user token, instead of the file above. |

## Tests

```powershell
.\build.ps1 test --release -p prestissimo-mcp
```

They cover argument checks, library-first song resolution (with fake library, catalogue and
player), the pipe client against a fake pipe server (reuse, reconnecting, never resending a
request the player may have received, starting a player and waiting for it, the identification
level), a started process inheriting none of prestissimo-mcp's handles, the built binary answering
`initialize` over stdio within 200 ms, and the built binary's stdout ending as soon as it exits
although the player it started (the `stand_in_player` example) runs on.

For the relay: `tests/parity.rs` sends the same messages to a stdio session and to the relay's
dispatch (every tool, the error cases, every protocol version, a 500-song queue) and requires
identical answers and identical player commands, plus 1,000 messages within a budget;
`tests/relay_link.rs` runs the link against a fake Worker on this PC (the bearer secret, envelope
ids, notifications, malformed frames, the keepalive, a 1,000-envelope burst within a budget,
dropped and replaced links, a Worker gone silent dropped at the silence limit, a new relay.json,
a removed one, one that cannot be read yet at start (tried again, not given up on), a readable
one refused, the backoff schedule against a refused secret, and the built prestissimo-relay's admin
commands). One more,
`tests/wrangler_dev.rs`, is ignored by default: it drives the real Worker under `wrangler dev`
(Node and `npm ci` in `relay/` needed): `.\build.ps1 test --release -p prestissimo-mcp --test wrangler_dev '--' --ignored`.
