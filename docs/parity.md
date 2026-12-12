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
| Library songs, Apple Music songs | have (one catalogue request per query answers every kind at once) |
| Albums (library and Apple Music) | have |
| Top results | have (the answer's Top Results, first in the list, any kind; Enter plays, opens or starts it) |
| Artists | have (your library's artists by name, case and accents aside, open the library artist view; Apple Music's open their page) |
| Playlists | have (your library's by name, opened from the library; Apple Music's open as their page) |
| Stations | have (Apple Music's stations section; Enter plays one) |
| Radio shows and episodes | have (radio shows are searched with the rest (`apple-curators` of kind Show) and listed as Radio Shows, with any episode Apple lists among the stations; Enter opens one) |
| Browse categories (genres, moods, charts) | have (with the box empty: Apple's browse categories from the `search-landing` recommendations, Charts among them, and the genres; a genre opens its charts and its editorial page, a category its room) |
| Music videos, video extras | n/a (video) |

## Home

| Feature | Status |
|---|---|
| Top Picks for You | have (first on Home: the `listen-now` recommendations answer when asked as the web app asks, with `platform=web` and the UTC offset in `timezone`; their first, hero shelf is Top Picks) |
| Recently Played | have (a Home shelf; Heavy Rotation follows it) |
| More Like (similar to an album or artist) | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Playlists Made for You (personal mixes) | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Decade and genre shelves | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Stations for You (personal, discovery, artist stations) | have (on Home and Radio; Enter plays the station) |
| Back in Rotation | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Find Your Mood | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| New Releases for You | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Replay (yearly top music) | have (Home shows every shelf Apple's recommendations send, in Apple's order) |
| Concerts near you | todo (needs a location setting: Apple's concert hub answers only for a location, a four-character geohash the web app takes from the browser, and answers HTTP 500 without one; Prestissimo has no location setting yet) |

## New (browse)

| Feature | Status |
|---|---|
| Featured carousel, updated playlists, curator shelves | have (New shows the editorial page's shelves) |
| Top songs of the year, trending songs | have (as New's editorial shelves) |
| New this week, recent releases, coming soon | have (as New's editorial shelves) |
| Daily Top 100, city charts | have (the Charts page, opened from New) |
| Only on Apple Music, DJ mixes | have (as New's editorial shelves) |
| Charts, genres, decades, moods and activities | have (Charts from New: top songs, albums and playlists; genre and mood shelves as the editorial page sends them) |
| Live radio and new radio episodes shelves | todo (built and tested without sound: the shelves show, Enter plays a live station live or an episode, as on Radio; awaiting the first live check, see Radio) |
| New music videos, interviews | n/a (video) |

## Radio

| Feature | Status |
|---|---|
| Algorithmic stations (personal, discovery, artist and mood stations) | have (they play on endlessly: more songs are fetched before the queue runs out, Autoplay waits, the now-playing bar names the station; the queue becomes the station's songs when the first ones arrive, and what plays meanwhile plays on) |
| Live Apple Music stations (Apple Music 1, Hits, Country, Chill and others) | todo (built and tested without sound: Enter plays it live, the queue becomes the broadcast, the now-playing bar says LIVE, the arrows do not seek, Space stops it and Space again joins it live; awaiting the first live check, `prestissimo-engine play ra.978194965 --seconds 30`: Apple's radio key server has never been sent our license request, see below) |
| Radio show episodes | todo (built and tested without sound: Enter plays an episode like a song, seekable, the episodes after it on its shelf following; `a`, `A` and the `.` menu queue one; a radio show, on Radio or an artist page, opens its page of episodes; awaiting the first live check with an episode id from Radio) |
| Local and international broadcasters | todo (needs a second playback path in the engine: Apple answers a TuneIn `.pls` of TuneIn's own advert prerolls and then the broadcaster's plain AAC or MP3 over HTTP (Shoutcast, ICY metadata), no DRM, which the engine's PlayReady path does not take; the prerolls need handling too. Listed on Radio; Enter says they cannot be played yet) |

Live stations and episodes are not songs: `webPlayback` refuses them, and the web player gets
them from `GET /v1/play/assets` (the station's play parameters, `keyFormat=web`): HLS of
fragmented MP4 AAC under `cbcs` (AES-CBC) with a PlayReady 4.3 key beside FairPlay's and
Widevine's, licensed at Apple's radio key server. Windows' PlayReady, as the engine opens it,
builds license requests for such keys (checked locally), so the engine plays them through its
radio path. This PC had no audio output while it was built, so Apple's radio license and the
sound itself are the first live check (`prestissimo-engine play ra.978194965 --seconds 30`);
until it passes these rows stay todo. The facts, and how shows, broadcasters, pins and concerts
are served: docs/radio.md.

## Library

| Feature | Status |
|---|---|
| Songs, Albums, Playlists, with their track lists | have |
| Play and Shuffle for an album or playlist | have |
| Recently Added | have (a page of the albums and playlists added most recently, newest first) |
| Artists (list, the artist's albums, Play and Shuffle) | have (Enter shows the artist's albums and songs in your library, `P` and `S` play them, and a line opens their Apple Music page) |
| Made for You | have (the personal mixes and Replay, from the library and Home) |
| Pins | have (the first shelf of Recently Added; Pin and Unpin in the `.` menu of library songs, albums, playlists and artists that carry a library id, such as the Artists page's; an artist found by name in search has no id to pin, so its menu offers Go to Artist only) |
| Favourite Songs (playlist) | have (as a playlist) |
| Music Videos | n/a (video) |

## Artist page

| Feature | Status |
|---|---|
| Play the artist, favourite the artist | have (on an artist's page `P` plays their top songs, `S` shuffles them, `F` favourites them through the web app's `/v1/me/favorites`; Favourite Artist in the `.` menu too) |
| Latest release, top songs, essential albums, albums, singles and EPs | have (the artist page's shelves) |
| Artist playlists, compilations, appears on | have (the artist page's shelves) |
| Similar artists | have (the artist page's last shelf) |
| Radio shows | have (the artist page's Radio Shows shelf; Enter opens the show's page of episodes) |
| Upcoming concerts | todo (readable: the artist view `all-upcoming-concerts` gives each concert's name, dates and venue; not shown yet because the shelf contract has no concert item) |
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
| Sign in | have (Apple's own sign-in page; also Settings' Sign in again) |
| Sign out | have (Settings' Sign out, asked first, also stops playback; or `prestissimo setup --sign-out`; both delete the saved token and the sign-in window's data. After Settings' Sign out, or a new sign-in, every background worker (search, pages, actions, Autoplay, lyrics, library sync) makes its Apple Music client afresh, so nothing goes on with the old account) |
| Settings | have (`,` or the sidebar: Account, Playback with Hide explicit songs and Windows' per-app output, Library with Sync now and Auto sync, AI assistants connected and disconnected in place, Interface with the start screen, About with the update check; choices saved) |
| Help | have (Settings' Help opens the README in the browser; `?` lists every key from anywhere) |
| Transfer Music, Open in Music | n/a (hand-offs to Apple's own apps) |

## Prestissimo extras the web app does not have

Instant song starts (warm-up and prefetch), media keys while a game has focus, AI clients
(Claude Code, Codex, Claude Desktop, claude.ai), a terminal UI that uses no browser engine.
