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
  (crates/library), so browsing and search never wait on the network. Search also shows Apple
  Music's Top Results and its artists, albums, songs, playlists, stations and radio shows, one
  request fetched in the background once you pause typing, so anything on Apple Music is one
  Enter away.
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

Prestissimo starts on Home (Settings can change that). `1` Home, `2` New, `3` Radio, `4` Search, `5` Songs, `6` Albums, `7`
Artists, `8` Playlists, `9` Queue (`Alt+1` to `Alt+9` also while typing a search), `/` search,
`Enter` play (from the search box it also leaves the box), `Esc` back, `Space` pause, `n` / `p`
next and previous, `Left` / `Right` seek 5 s, `+` / `-` volume, `a` add to queue, `A` play next,
`s` shuffle the queue, `r` repeat, `o` Autoplay, `l` lyrics, `,` Settings, `?` every key, `q`
quit (`Alt+,` and `Alt+?` also while typing a search). In an opened album or playlist, `P` plays
all of it in order and `S` shuffles all of it.

On a terminal at least 100 columns wide the sidebar shows on the left, as on the web: Home, New,
Radio, Search, your Library (Recently Added, Artists, Albums, Songs, Made for You), your
playlists and the Queue. `Tab` moves between it and the list (in the search box `Tab` leaves the
box for the results, as `Esc` does; a Tab inside pasted text stays a space), `Up` / `Down` and
`Enter` work in it, and `b` hides or shows it (remembered).

Search lists, under a header each: Top Results (Apple Music's best matches of any kind), then
your library's Songs, Albums, Artists and Playlists (as you type, case and accents aside), then
Apple Music's Artists, Albums, Songs, Playlists, Stations and Radio Shows. `Enter` plays a song
(the rest of its section follows), opens an album in place (`Esc` back), opens an artist (a
library artist shows what your library holds of them), a playlist or a radio show, and plays a
station; `.` works on every row. With the box empty it lists Apple Music's browse categories
(Charts among them) and the genres: `Enter` opens one (a genre shows its charts and its editorial
page); should they fail to load, `r` tries again. On an artist's page `P` plays their top songs
in order, `S` shuffles them and `F` adds the artist to your Favourites (again: removes them).

Home, New, Radio, Charts (from New), artist and album pages are rows of shelves: `Up` / `Down`
move between shelves, `Left` / `Right` along one, `PageUp` / `PageDown` a screen at a time.
`Enter` plays a song (the rest of its shelf follows it), opens an album, playlist or artist, or
plays a station; `Esc` goes back to where you came from. An album or playlist from your library
opens as a page there too (its songs from your library), so `Esc` returns to the shelf; the
sidebar opens your playlists in the Playlists view. An album page lists its tracks on top (`P` and
`S` work there), then more by the artist and what else Apple suggests. A page that could not load
says why; `r` tries again. A station starts when its first songs arrive (what plays meanwhile
plays on), then keeps playing its songs until you play something else (Autoplay waits meanwhile).
A live station (Apple Music 1 and the others) plays live: the now-playing bar says LIVE, `Left` /
`Right` do not seek, and `Space` stops it; `Space` again joins it live. A radio show opens its page
of episodes; an episode plays like a song (it seeks, the episodes after it follow). Broadcasters'
own stations (TuneIn) cannot be played. Recently Added starts with your library's pins.

`.` opens the actions menu, as the web app's "more" button does, for whatever is under the cursor
(a song, album, playlist, artist or station) or, with nothing selected, for the playing song: Play
Next, Play Last, Favourite, Suggest Less, Add to Library or Delete from Library (asked first: `y`
deletes), Add to Playlist (or a new one), Go to Artist, Go to Album, Create Station, View Credits,
Copy Link, and Pin or Unpin for what is in your library. A library artist found by name goes to
what your library holds of them; a browse category or a radio show opens; an episode plays next
or last; a live station has its link. A heart marks your Favourite songs. `m` mutes and unmutes.

Autoplay (on unless you turn it off with `o`): when the queue is about to run out, songs like its
last one (that artist's top songs and similar artists') follow it, listed under "Autoplay" in the
queue.

Settings (`,`, or the sidebar's last row) is one page of sections: `Up` / `Down` pick an item,
`Enter` or `Space` runs or toggles it, `Left` / `Right` change an option, `Esc` goes back.
Account: signed in or not, your storefront, Sign in again, Sign out (asked first: `y` signs
out). Playback: Autoplay, the warm-up at start, lyrics open at start, Hide explicit songs (left
out of search, pages, Autoplay and stations), and the sound output (Windows' own per-app output
setting, and its sound settings). Library: when it last synced, how many songs, Sync now, and
Auto sync every 1, 6 or 24 hours. AI assistants: Claude Code, Codex, Claude Desktop and claude.ai,
connected or not; `Enter` connects or disconnects one (claude.ai is set up in a terminal: `Enter`
copies the command). Interface: the sidebar, and the screen Prestissimo opens on (Home, Search,
Songs or the last screen). About and help: the version, Check for updates (asked of GitHub when
you pick it or reach the section), Copy the update command, every key, and the README. Your
choices are saved.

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
