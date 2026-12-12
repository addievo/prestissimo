# Prestissimo

**The fastest way to play Apple Music.**

Next song in 62 ms. Seek in 10 ms. Pause in 1 ms. A native Apple Music player for Windows that
lives in the terminal. No browser engine, no
webview: audio is decrypted and played by Windows' own PlayReady through Media Foundation, with
your own Apple Music subscription.

## Why

The desktop options are web players in a wrapper (Apple's own app, Cider and friends). They take
hundreds of megabytes, wake the GPU and stutter games. prestissimo is a small terminal app and a
separate playback engine that only lives while music plays.

## How fast

Measured head to head against Apple Music on an M1 MacBook Air, same songs, same definition
(command until the playback clock is running):

| | Apple Music (M1 Mac) | prestissimo (Windows) |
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

- `prestissimo` (crates/tui): the terminal UI (ratatui). It reads a local SQLite copy of your library
  (crates/library), so browsing and search never wait on the network. Search also shows an
  "Apple Music" section with catalogue results, fetched in the background once you pause typing,
  so anything on Apple Music is one Enter away.
- `prestissimo-engine` (crates/engine): the playback process. It asks Apple for the AES-CTR stream of a
  song, wraps its key id in a PlayReady header, lets Windows' PlayReady module build the license
  challenge and posts it to Apple's license server, then feeds the still-encrypted samples to a
  protected Media Foundation pipeline. The key never leaves Windows' protected process.
- Speed comes from prediction: the engine warms Windows' protected path silently on launch,
  prepares the song under the cursor and the next songs in the queue, pre-builds the next one
  paused, and hands over when a song ends (about 11 ms gap).
- The engine exits after 10 idle minutes: while it runs, Windows' display-protection watchdog
  for PlayReady costs about a third of a CPU core (on this NVIDIA setup), so it only runs while
  you are using the player.

## Install

One line in PowerShell (no admin):

```powershell
irm https://github.com/addievo/prestissimo/releases/latest/download/install.ps1 | iex
```

It downloads the latest release, checks it against its published SHA-256, installs it for your
account and adds `prs` (and a Start menu entry). Then type `prs`.

To build it yourself instead (needs Rust: rustup with the MSVC toolchain):

```powershell
git clone https://github.com/addievo/prestissimo; cd prestissimo
powershell -ExecutionPolicy Bypass -File .\install.ps1   # builds, installs, adds to PATH
```

The first start opens Apple's own sign-in (music.apple.com, in a small window that only goes to
Apple's sites), picks up your sign-in from there, checks it with Apple and keeps it readable only
by your Windows account. Whenever Apple asks you to sign in again, the window comes back by
itself. More, including AI clients and uninstalling: docs/setup.md.

Prestissimo is an unofficial player: it uses music.apple.com's own web endpoints and the web
player's public developer token, so an Apple change can break it until it is updated.

An audio output must be active (Windows renders protected audio only to a real endpoint). The
very first song after installing or updating takes a few seconds longer: Windows checks a new
engine binary the first time it plays protected audio.

## Keys

`1` to `5` switch views (`Alt+1` to `Alt+5` also while typing a search), `/` search, `Enter`
play (from the search box it also leaves the box), `Esc` back, `Space` pause, `n` / `p` next and
previous, `Left` / `Right` seek 5 s, `+` / `-` volume, `a` add to queue, `A` play next, `s` shuffle
the queue, `r` repeat, `o` Autoplay, `l` lyrics, `q` quit. In an opened album or playlist, `P` plays
all of it in order and `S` shuffles all of it.

Autoplay (on unless you turn it off with `o`): when the queue is about to run out, songs like its
last one (that artist's top songs and similar artists') follow it, listed under "Autoplay" in the
queue.

The keyboard's media keys, headset buttons and the Windows media overlay work too, also while a
game has focus.

## AI clients (MCP)

`prestissimo-mcp` (crates/mcp) lets Claude Code, Codex and Claude Desktop play, search and queue music:
"play something from my Chill playlist", "what's playing?", "skip this". If the player is not
open, it starts one without a window. Measured: handshake 3 ms, library search 3 ms, next song
42 ms. Lyrics are never exposed to AI clients. Setup: `prestissimo connect claude-code` (or `codex`,
`claude-desktop`); details in crates/mcp/README.md. Access from claude.ai
(web and mobile) is experimental: `prestissimo connect claude-web`, see docs/remote-mcp.md.

## Development

`.\build.ps1 test --release --workspace` runs every test, including speed budgets at 50,000
songs. Diagnostics: `prestissimo-engine play <id or search terms> --seconds 20`, `prestissimo-engine devices`,
`PRESTISSIMO_TRACE=1` for millisecond-stamped engine traces.

## License

prestissimo is free software under the GNU Affero General Public License v3.0 (AGPL-3.0-only); see
LICENSE. The files in crates/media come from snowlark and stay under the Mozilla Public License
2.0 (see crates/media/NOTICE.md); MPL-2.0 allows them to be part of this AGPL work.

prestissimo is not affiliated with or endorsed by Apple. It plays music only for your own Apple Music
subscription, through Windows' own PlayReady; it does not remove or bypass any protection.
