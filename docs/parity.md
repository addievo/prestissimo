# Feature parity with Apple Music on the web

Every screen of music.apple.com (signed in, December 2026) was saved and its features listed: 22
screens, 213 features (the sidebar and player bar repeat on every screen). This is the
checklist Prestissimo is built against. Status: **have**,
**todo**, or **n/a** (cannot exist in a terminal player, said plainly).

## Player and queue

| Feature | Status |
|---|---|
| Play, pause, next, previous, seek, volume | have |
| Shuffle, repeat | have |
| Mute | have (`m`; the volume comes back) |
| Up Next (the queue), with reordering and removing | have (view, add next, add last, remove) |
| AutoPlay (keeps playing similar music when the queue ends) | have |
| Lyrics, time-synced | have |
| Media keys, headset buttons, the Windows media overlay | have |

## Search

| Feature | Status |
|---|---|
| Library songs, Apple Music songs | have |
| Albums (library and Apple Music) | have |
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
| Top Picks for You | todo (the web app's Top Picks come from the `listen-now` grouping, which answers HTTP 400 to this client; Home shows the recommendations' own shelves instead) |
| Recently Played | have (a Home shelf; Heavy Rotation follows it) |
| More Like (similar to an album or artist) | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Playlists Made for You (personal mixes) | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Decade and genre shelves | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Stations for You (personal, discovery, artist stations) | have (on Home and Radio; Enter plays the station) |
| Back in Rotation | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Find Your Mood | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| New Releases for You | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Replay (yearly top music) | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Concerts near you | todo (needs a location) |

## New (browse)

| Feature | Status |
|---|---|
| Featured carousel, updated playlists, curator shelves | have (New shows the editorial page's shelves) |
| Top songs of the year, trending songs | have (as New's editorial shelves) |
| New this week, recent releases, coming soon | have (as New's editorial shelves) |
| Daily Top 100, city charts | have (the Charts page, opened from New) |
| Only on Apple Music, DJ mixes | have (as New's editorial shelves) |
| Charts, genres, decades, moods and activities | have (Charts from New: top songs, albums and playlists; genre and mood shelves as the editorial page sends them) |
| Live radio and new radio episodes shelves | have (shown; live stations and episodes cannot be played yet) |
| New music videos, interviews | n/a (video) |

## Radio

| Feature | Status |
|---|---|
| Algorithmic stations (personal, discovery, artist and mood stations) | have (they play on endlessly: more songs are fetched before the queue runs out, Autoplay waits, the now-playing bar names the station; the queue becomes the station's songs when the first ones arrive, and what plays meanwhile plays on) |
| Live Apple Music stations (Apple Music 1, Hits, Country, Chill and others) | todo (listed on Radio; playing one says "Live radio stations cannot be played yet": a live stream, not songs, feasibility to confirm) |
| Radio show episodes | todo |
| Local and international broadcasters | todo |

## Library

| Feature | Status |
|---|---|
| Songs, Albums, Playlists, with their track lists | have |
| Play and Shuffle for an album or playlist | have |
| Recently Added | have (a page of the albums and playlists added most recently, newest first) |
| Artists (list, the artist's albums, Play and Shuffle) | have (Enter shows the artist's albums and songs in your library, `P` and `S` play them, and a line opens their Apple Music page) |
| Made for You | have (the personal mixes and Replay, from the library and Home) |
| Pins | todo |
| Favourite Songs (playlist) | have (as a playlist) |
| Music Videos | n/a (video) |

## Artist page

| Feature | Status |
|---|---|
| Play the artist, favourite the artist | todo |
| Latest release, top songs, essential albums, albums, singles and EPs | have (the artist page's shelves) |
| Artist playlists, compilations, appears on | have (the artist page's shelves) |
| Similar artists | have (the artist page's last shelf) |
| Upcoming concerts, radio shows | todo |
| Music videos | n/a (video) |

## Album and playlist pages

| Feature | Status |
|---|---|
| Track list with play per track, totals | have |
| Editorial notes | have (album and artist pages, a few lines under the title) |
| Other versions, more by the artist, featured on, you might also like | have (shelves under an album page's tracks) |
| Preview | n/a (Prestissimo plays the whole song) |
| Delete from library | have (`.` on a library album or playlist; asked first) |

An album or playlist from your library opened from a shelf opens as a page (its songs from the
library, `Esc` back to the shelf); the sidebar opens your playlists in the Playlists view.

## Song, album and playlist actions (the "more" menus)

`.` opens the menu for whatever is under the cursor (in any list, search section, queue, shelf or
the sidebar's playlists) or, with nothing selected, for the playing song.

| Feature | Status |
|---|---|
| Play next, play last | have (A and a; also in the `.` menu, Apple Music albums and playlists too) |
| Favourite, suggest less | have (`.` menu; a heart marks Favourite songs in lists and the now-playing bar) |
| Add to library, delete from library | have (`.` menu; delete is asked first; the library syncs again after) |
| Add to playlist, create playlist | have (`.` menu: the editable library playlists, or a new one by name) |
| Go to artist, go to album | have (`.` menu) |
| Create station | have (`.` menu) |
| View credits | have (`.` menu, a scrollable overlay) |
| Share, copy link | have (Copy Link in the `.` menu puts the link on the clipboard) |
| Copy embed code | n/a (web pages only) |

## Account

| Feature | Status |
|---|---|
| Sign in | have (Apple's own sign-in page) |
| Sign out | have (`prestissimo setup --sign-out` deletes the saved token and the sign-in window's data) |
| Settings | have (in the terminal: keys and saved state) |
| Help | todo (link to the docs) |
| Transfer Music, Open in Music | n/a (hand-offs to Apple's own apps) |

## Prestissimo extras the web app does not have

Instant song starts (warm-up and prefetch), media keys while a game has focus, AI clients
(Claude Code, Codex, Claude Desktop, claude.ai), a terminal UI that uses no browser engine.
