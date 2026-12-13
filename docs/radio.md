# Radio: how Apple serves it, and what Prestissimo does with it

Learned in December 2026 from music.apple.com's own player (its public JavaScript) and read-only
requests to Apple Music (catalogue GETs, the stream lookup GET, the playlists and init segments).
No license was requested for radio while this was written, and no sound was played.

## What is what

| Kind | How Apple marks it | Example |
|---|---|---|
| Live station | `stations`, `isLive: true`, `playParams.format: stream`, `hasDrm: true` | Apple Music 1 (`ra.978194965`), Hits, Country, Chill |
| Radio show episode | `stations`, `streamingRadioSubType: Episode`, `playParams.streamingKind: 1`, a `durationInMillis` | "Latest Radio Episodes" on Radio |
| Radio show | `apple-curators` with `kind: Show` (its host in `showHostName`) | "All Shows", an artist's "Radio Shows" |
| Broadcaster | `stations`, `streamingRadioSubType: Shoutcast`, `streamingKind: 2`, `hasDrm: false`, a `stationProviderName` (TuneIn) | "International Broadcasters" |
| Algorithmic station | `stations`, `playParams.format: tracks` | personal, artist, genre and mood stations |

## Live stations and episodes

- `webPlayback` (what songs use) refuses them: `failureType` 1010 (`NoSalableAdamId`).
- The web player asks `GET /v1/play/assets` with the station's `playParams` as the query plus
  `keyFormat=web`. The answer names an HLS master playlist (on `itsliveradio.apple.com`), a key
  server (`https://linear.tv.apple.com/v1/radio/streaming-key-delivery`) and FairPlay and
  Widevine certificate URLs.
- The master playlist offers AAC-LC (`mp4a.40.2`, 256 to 282 kbps) and HE-AAC (`mp4a.40.5`,
  64 to 70 kbps). Each media playlist is fragmented MP4 (`EXT-X-MAP`, segments of 16 s).
- Encryption: `METHOD=SAMPLE-AES` with three keys side by side: `KEYFORMAT="com.microsoft.playready"`
  (a data URI holding a PlayReady Object with a **4.3 header, `ALGID` AESCBC**, one key),
  Widevine (`urn:uuid:edef8ba9-...`) and FairPlay (`com.apple.streamingkeydelivery`). The init
  segment carries PlayReady and Widevine `pssh` boxes; its `schm` is **`cbcs`** (AES-CBC, a
  constant IV, pattern 0:0, that is every block of a sample). The station lists
  `supportedDrms: ["fairplay", "playready", "widevine"]`.
- Live: a window of 10 segments (160 s), `EXT-X-MEDIA-SEQUENCE` moving on, no `EXT-X-ENDLIST`.
  Episodes: `EXT-X-PLAYLIST-TYPE:VOD` with `EXT-X-ENDLIST`, a file per segment (`.m4s`).
- License request (what the web player posts to the key server, with the developer token and
  the user token): `{"challenge", "uri": <the PlayReady EXT-X-KEY URI>, "key-system":
  "com.microsoft.playready"}` plus `"event": "beats1"` for a live audio station, or `"adamId"`,
  `"isLibrary": false`, `"user-initiated": true` for an episode. The answer carries `license`
  (base64) where `status` is 0; -1004 means too many devices, -1017 not in this country.

Songs play as AES-CTR (`ctrp256`) through Windows' PlayReady; radio is AES-CBC. Checked locally:
Windows' PlayReady, opened as the engine opens it (software security), builds a license request
for a 4.3 AESCBC header (the engine test `drm::tests::the_system_module_asks_for_an_aes_cbc_key`,
run by hand; nothing is sent). The protected media source passes `cbcs` samples to Media
Foundation as `MF_SAMPLE_ENCRYPTION_PROTECTION_SCHEME_AES_CBC`. So radio is built: the engine
plays `ra.` ids through `crates/engine/src/radio.rs`.

Seen working on 2026-12-13 for live radio: Apple's radio key server licenses our PlayReady
challenge, and Windows decrypts and renders `cbcs` AAC. Apple Music 1 played in real time, with
the live playlist read again as it went. Two faults stood in the way, both now fixed and tested:

- Apple's segments carry an empty `senc` (no entries). The reader took that as the samples'
  auxiliary information and never applied the `tenc` constant IV, so every sample went to Windows
  with an all-zero IV: decryption gave garbage, the decoder dropped every frame, the pipeline
  drained the queue at once and the clock never moved. The constant IV now goes to every sample
  first (`cenc::read_traf`), and a CBC IV is always passed whole (16 bytes).
- An episode's `tenc` names no key (an all-zero key id); the real one is only in the PlayReady
  header. Samples asked Windows for key zero, which no license holds, and the pipeline waited
  for ever without an error. The header's key id now stands in for an all-zero one
  (`drm::playready_kid`, `StreamSpec::default_key_id`).

Episodes were heard after the second fix, with the engine driven as the app drives it (warm-up
at launch, then Play): three plays in a row each started in about 2 s and ran in real time, then
Apple Music 1 (3.9 s) and a song (1.0 s) on the same engine.

Known: in a cold engine process with no warm-up (`prestissimo-engine play <episode id>` run on
its own), an episode sometimes never starts: Windows' protected pipeline does not start the
source, with no error. The live station and songs start there after Windows' usual one-time
wait. The app always warms its engine at launch, so it does not meet this; with the warm-up
turned off in Settings an episode played first could.

The live check list:

1. Apple Music 1 plays within a few seconds, and the now-playing bar says LIVE.
2. It keeps playing past a programme change (the stream's `EXT-X-DISCONTINUITY`; the engine
   prints "the live stream's times started afresh" when it re-bases), ideally for an hour.
3. Space stops it; Space again joins it live.
4. An episode plays, seeks back and forth (a far seek forward past the downloaded part is slow:
   the streamer fetches up to it), and its memory stays small (the engine downloads at most two
   minutes ahead of playback).

## How Prestissimo plays them

- Live: playback joins three target durations behind the live edge (HLS's rule), the playlist is
  read again every target duration (half of one when nothing was new), sample times are moved to
  start at 0:00, a key or init segment the stream moves on to is licensed or read before its
  segments. After a discontinuity (`EXT-X-DISCONTINUITY`, a new init segment, or sample times
  that jump by more than 2 s) the times are moved again so the feed's clock goes on from the
  end of the last sample. No seeking, no end. In the app the queue becomes the broadcast alone,
  the now-playing bar says LIVE, the arrows do not seek, and Space stops it: Space again joins it
  live.
- Episodes: like songs, seekable, the episodes after it on its shelf following it. Unlike a song
  an episode (an hour or more) is not downloaded whole at once: the streamer stays at most two
  minutes of audio ahead of playback and rests until about one minute is left (a seek, or the
  engine waiting for data, wakes it at once). What was played stays downloaded, so seeking back is
  instant (about 115 MB per hour listened at 256 kbps).
- Radio is not prefetched or warmed (a live window moves on, and a warm-up would license and
  start the stream unasked), and Autoplay never takes radio as a seed.
- In the actions menu a live station in the queue is the station (Copy Link) and an episode is
  the episode (Play Next, Play Last): never a song, so nothing is rated, added to the library or
  to a playlist under an `ra.` id.

## Shows

A show's page is `GET /v1/catalog/{sf}/apple-curators/{id}` (name, host, notes, and its grouping)
then `GET /v1/editorial/{sf}/groupings/{grouping id}?platform=web`: Latest Episodes, episodes by
range, albums, featured playlists, You Might Also Like (more shows), As Heard On (the live
station). The app opens it as the page `show:<id>`.

## Broadcasters

`/v1/play/assets` answers a TuneIn `.pls` (`pls.tunein.com`) listing TuneIn's own advert and
preroll clips first, then the broadcaster's stream: plain AAC or MP3 over HTTP (Shoutcast, ICY
metadata), no DRM. These are other companies' streams, not Apple's, outside the engine's path
(Apple's HLS through Windows' PlayReady). Playing them needs a second, plain path in the engine
(Media Foundation plays such streams directly) and a way past TuneIn's prerolls: not impossible,
not built. They stay listed on Radio and say plainly that they cannot be played yet.

## Pins

`GET /v1/me/library/pins?meta=libraryPin&limit=6&...`: library items (songs, albums, playlists,
artists) with `meta.libraryPin` (`action`: play, shuffle or drillIn; `positionUUID`). Pin is
`POST /v1/me/library/pins/{library id}` (no body; HTTP 400 past six pins), Unpin `DELETE` of the
same path; the web app also moves a pin (`POST ...?after=`) and changes its action
(`PATCH ...?action=`). Prestissimo shows the pins as the first shelf of the library's Recently
Added, and Pin and Unpin are in the `.` menu of library items.

## Concerts

- Upcoming concerts of an artist: the artist view `all-upcoming-concerts`
  (`include[concerts]=venues`): each concert's name, start and end time, time zone and venue.
  Readable, not shown: the shelf contract has no concert item yet.
- Concerts near you: `GET /v1/concerts/{sf}/hub?containers=...&geoHashLocation=<4 characters>`.
  Without a location it answers HTTP 500; the web app takes the location from the browser.
  Prestissimo has no location setting yet (a todo: a city in Settings would do).
