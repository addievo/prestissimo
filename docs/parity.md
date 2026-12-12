# Feature parity with Apple Music on the web

Every screen of music.apple.com (signed in, December 2026) was saved and its features listed: 22
screens, 213 features (the sidebar and player bar repeat on every screen). This is the
checklist Prestissimo is built against. Status: **have**, **building** (in the next release),
**todo**, or **n/a** (cannot exist in a terminal player, said plainly).

## Player and queue

| Feature | Status |
|---|---|
| Play, pause, next, previous, seek, volume | have |
| Shuffle, repeat | have |
| Mute | todo |
| Up Next (the queue), with reordering and removing | have (view, add next, add last, remove) |
| AutoPlay (keeps playing similar music when the queue ends) | building |
| Lyrics, time-synced | have |
| Media keys, headset buttons, the Windows media overlay | have |

## Search

| Feature | Status |
|---|---|
| Library songs, Apple Music songs | have |
| Albums (library and Apple Music) | building |
| Top results | todo |
| Artists | todo |
| Playlists | todo |
| Stations | todo |
| Radio shows and episodes | todo |
| Browse categories (genres, moods, charts) | todo |
| Music videos, video extras | n/a (video) |

## Home

| Feature | Status |
|---|---|
| Top Picks for You | todo |
| Recently Played | todo |
| More Like (similar to an album or artist) | todo |
| Playlists Made for You (personal mixes) | todo |
| Decade and genre shelves | todo |
| Stations for You (personal, discovery, artist stations) | todo |
| Back in Rotation | todo |
| Find Your Mood | todo |
| New Releases for You | todo |
| Replay (yearly top music) | todo |
| Concerts near you | todo (needs a location) |

## New (browse)

| Feature | Status |
|---|---|
| Featured carousel, updated playlists, curator shelves | todo |
| Top songs of the year, trending songs | todo |
| New this week, recent releases, coming soon | todo |
| Daily Top 100, city charts | todo |
| Only on Apple Music, DJ mixes | todo |
| Charts, genres, decades, moods and activities | todo |
| Live radio and new radio episodes shelves | todo |
| New music videos, interviews | n/a (video) |

## Radio

| Feature | Status |
|---|---|
| Algorithmic stations (personal, discovery, artist and mood stations) | todo |
| Live Apple Music stations (Apple Music 1, Hits, Country, Chill and others) | todo (feasibility to confirm: a live stream, not songs) |
| Radio show episodes | todo |
| Local and international broadcasters | todo |

## Library

| Feature | Status |
|---|---|
| Songs, Albums, Playlists, with their track lists | have |
| Play and Shuffle for an album or playlist | building |
| Recently Added | todo |
| Artists (list, the artist's albums, Play and Shuffle) | todo |
| Made for You | todo |
| Pins | todo |
| Favourite Songs (playlist) | have (as a playlist) |
| Music Videos | n/a (video) |

## Artist page

| Feature | Status |
|---|---|
| Play the artist, favourite the artist | todo |
| Latest release, top songs, essential albums, albums, singles and EPs | todo |
| Artist playlists, compilations, appears on | todo |
| Similar artists | todo |
| Upcoming concerts, radio shows | todo |
| Music videos | n/a (video) |

## Album and playlist pages

| Feature | Status |
|---|---|
| Track list with play per track, totals | have |
| Editorial notes | todo |
| Other versions, more by the artist, featured on, you might also like | todo |
| Preview | n/a (Prestissimo plays the whole song) |
| Delete from library | todo |

## Song, album and playlist actions (the "more" menus)

| Feature | Status |
|---|---|
| Play next, play last | have (A and a) |
| Favourite, suggest less | todo |
| Add to library, delete from library | todo |
| Add to playlist, create playlist | todo |
| Go to artist, go to album | todo |
| Create station | todo |
| View credits | todo |
| Share, copy link | todo (copy link to the clipboard) |
| Copy embed code | n/a (web pages only) |

## Account

| Feature | Status |
|---|---|
| Sign in | have (Apple's own sign-in page) |
| Sign out | todo (forget the token) |
| Settings | have (in the terminal: keys and saved state) |
| Help | todo (link to the docs) |
| Transfer Music, Open in Music | n/a (hand-offs to Apple's own apps) |

## Prestissimo extras the web app does not have

Instant song starts (warm-up and prefetch), media keys while a game has focus, AI clients
(Claude Code, Codex, Claude Desktop, claude.ai), a terminal UI that uses no browser engine.
