# amtui

A native Apple Music player for Windows that lives in the terminal. No browser engine, no
webview: audio is decrypted and played by Windows' own PlayReady through Media Foundation, with
your own Apple Music subscription.

## Why

The desktop options are web players in a wrapper (Apple's own app, Cider and friends). They take
hundreds of megabytes, wake the GPU and stutter games. amtui is a small terminal app and a
separate playback engine that only lives while music plays.

## How fast

Measured head to head against Apple Music on an M1 MacBook Air, same songs, same definition
(command until the playback clock is running):

| | Apple Music (M1 Mac) | amtui (Windows) |
|---|---|---|
| Cold start, playing at once | 4.54 s | 4.75 s |
| New song, not queued | 5.82 s | 1.55 s (63 ms if the cursor rested on it) |
| Next song (queued) | 149 / 533 / 6,063 ms | 62 to 63 ms |
| Jump to 3 s before the end, next song | 50 / 1,295 ms | 93 / 167 ms |
| Seek to 1:00 | 60 to 452 ms | 10 to 12 ms |
| Pause | 108 to 124 ms | 0 to 1 ms |
| Resume | 166 to 208 ms | 32 to 64 ms |

Memory while playing: about 105 MB (engine plus Windows' protected media process) against about
490 MB for Apple Music on the Mac. Search over a 50,000-song library answers in under 2 ms; the
first frame draws in about 1 ms; the app sleeps (0% CPU) when idle.

## How it works

- `am` (crates/tui): the terminal UI (ratatui). It reads a local SQLite copy of your library
  (crates/library), so browsing and search never wait on the network. Search also shows an
  "Apple Music" section with catalogue results, fetched in the background once you pause typing,
  so anything on Apple Music is one Enter away.
- `am-engine` (crates/engine): the playback process. It asks Apple for the AES-CTR stream of a
  song, wraps its key id in a PlayReady header, lets Windows' PlayReady module build the license
  challenge and posts it to Apple's license server, then feeds the still-encrypted samples to a
  protected Media Foundation pipeline. The key never leaves Windows' protected process.
- Speed comes from prediction: the engine warms Windows' protected path silently on launch,
  prepares the song under the cursor and the next songs in the queue, pre-builds the next one
  paused, and hands over when a song ends (about 11 ms gap).
- The engine exits after 10 idle minutes: while it runs, Windows' display-protection watchdog
  for PlayReady costs about a third of a CPU core (on this NVIDIA setup), so it only runs while
  you are using the player.

## Setup

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1   # builds, installs, adds to PATH
am setup                                                 # your Apple Music sign-in token
am                                                       # first launch syncs your library
```

You need Rust (rustup, MSVC toolchain) to build. `am setup` explains where the token comes from
(the `media-user-token` cookie of music.apple.com after you sign in), reads it without showing
it, checks it with Apple and stores it readable only by your Windows account. Details, AI client
setup and uninstalling: docs/setup.md.

An audio output must be active (Windows renders protected audio only to a real endpoint). The
very first song after installing or updating takes a few seconds longer: Windows checks a new
engine binary the first time it plays protected audio.

## Keys

`/` search, `Enter` play (from the search box it also leaves the box), `Space` pause, `n` / `p`
next and previous, `Left` / `Right` seek 5 s, `+` / `-` volume, `a` add to queue, `A` play next,
`s` shuffle, `r` repeat, `l` lyrics, `1` to `5` views, `q` quit.

The keyboard's media keys, headset buttons and the Windows media overlay work too, also while a
game has focus.

## AI clients (MCP)

`am-mcp` (crates/mcp) lets Claude Code, Codex and Claude Desktop play, search and queue music:
"play something from my Chill playlist", "what's playing?", "skip this". If the player is not
open, it starts one without a window. Measured: handshake 3 ms, library search 3 ms, next song
42 ms. Lyrics are never exposed to AI clients. Setup: `am connect claude-code` (or `codex`,
`claude-desktop`); details in crates/mcp/README.md. Access from claude.ai
(web and mobile) is designed in docs/remote-mcp.md.

## Development

`.\build.ps1 test --release --workspace` runs every test, including speed budgets at 50,000
songs. Diagnostics: `am-engine play <id or search terms> --seconds 20`, `am-engine devices`,
`AM_TRACE=1` for millisecond-stamped engine traces.

## License

Not decided yet. The files vendored from snowlark (crates/media) are MPL-2.0 and stay so; see
crates/media/NOTICE.md.
